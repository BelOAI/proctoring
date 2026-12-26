//! Durable local session journal and file-backed evidence queue.
//!
//! Finalized media is written to a same-directory temporary file, flushed,
//! atomically renamed, and only then marked uploadable in SQLite. A restart
//! reconciles the rename-before-database-commit crash window. Upload receipts
//! and final-manifest acknowledgement are durable prerequisites for cleanup.

use base64::{Engine, engine::general_purpose::STANDARD};
use md5::Md5;
use proctoring_contracts::{
    CoverageRange, EvidenceReceipt, EvidenceRegistration, EvidenceState, SessionEvent,
    SessionManifestReceipt, SessionManifestRequest, SessionStatus,
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use thiserror::Error;
use uuid::Uuid;

pub mod live_audio;
pub mod upload;

const MAX_SEGMENT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const COPY_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum JournalError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid evidence metadata: {0}")]
    InvalidMetadata(&'static str),
    #[error("segment identity already exists with different metadata or state")]
    SegmentConflict,
    #[error("segment was not found")]
    SegmentNotFound,
    #[error("storage receipt does not match the finalized segment")]
    ReceiptMismatch,
    #[error("server manifest receipt does not cover the exact confirmed local object set")]
    ManifestMismatch,
    #[error("session event sequence was reused with different content")]
    EventConflict,
    #[error("session evidence manifest has been proposed; local writes are sealed")]
    SessionFinalizing,
    #[error("only segments acknowledged by storage and a completed manifest may be removed")]
    CleanupNotAuthorized,
    #[error("segment exceeds the configured 5 GiB single-object limit")]
    SegmentTooLarge,
    #[error("MP4 segment does not pass the fMP4-v1 media check")]
    InvalidFmp4,
    #[error("local segment is not finalized and cannot be uploaded")]
    SegmentNotFinalized,
    #[error("a prior write was interrupted; preserve it and record an explicit coverage gap")]
    InterruptedWrite,
}

#[derive(Debug, Clone)]
pub struct FinalizedSegment {
    pub session_id: Uuid,
    pub registration: EvidenceRegistration,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentReceipt {
    pub object_id: Uuid,
    pub state: String,
    pub upload_attempts: u32,
    pub last_error: Option<String>,
    pub receipt_json: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ManifestProposal {
    pub request: SessionManifestRequest,
    /// SHA-256 of the server's canonical manifest payload.
    pub sha256: String,
}

/// Stable participant-facing failure reasons shared by the journal and desktop IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "code", content = "params", rename_all = "snake_case")]
pub enum FailureReason {
    OperationFailed,
    AuthorizationFailed,
    AuthorizationExpired,
    AuthorizationCanceled,
    AuthorizationDenied,
    AuthorizationRetry,
    AuthorizationRestart,
    SavedCredentialMissing,
    SavedCredentialLocked,
    SavedUploadExpired,
    StorageUnavailable,
    StorageStatus { status: u16 },
    ServerUnavailable,
    ServerStatus { status: u16 },
    LocalEvidenceUnreadable,
    UploadUrlExpired,
    UploadFailed,
    SubmissionFailed,
    PendingEvidence,
    UploadDeadlinePassed,
    ReceiptRequired,
    CaptureActive,
    UpdateBlocked,
    PolicyChanged,
    PolicyUnavailable,
    LiveRequired,
    LiveRequestRequired,
    RecordingChanged,
    DevicesChanged,
    RecordingWindowExpired,
    RecordingFailed,
    SharingFailed,
    GazeUnavailable,
}

fn read_failure_reason(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<FailureReason>> {
    let stored: Option<String> = row.get(index)?;
    // Entries from older or newer builds can still be displayed with the generic guidance.
    Ok(stored.and_then(|data| serde_json::from_str(&data).ok()))
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSession {
    pub id: String,
    pub status: String,
    pub created_at: i64,
    pub recording_deadline: i64,
    pub upload_deadline: i64,
    pub pending_segments: i64,
    pub confirmed_segments: i64,
    pub waiting_retry_segments: i64,
    pub interrupted_segments: i64,
    pub last_upload_error: Option<String>,
    pub last_upload_reason: Option<FailureReason>,
    pub submission_requested: bool,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceQueue {
    pub pending_bytes: u64,
    pub confirmed_bytes: u64,
    pub next_retry_at: Option<i64>,
    pub submission_requested: bool,
    pub submission_locked: bool,
    pub submission_error: Option<String>,
    pub submission_error_reason: Option<FailureReason>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedEvent {
    pub id: String,
    pub session_id: String,
    pub sequence: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: i64,
}

pub struct Journal {
    db: Connection,
    media_root: PathBuf,
    on_segment_ready: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(feature = "ci-fault-injection")]
    media_write_failure_after_bytes: Option<u64>,
}

fn ocr_bytes(raw: &[u8]) -> Vec<u8> {
    let value = serde_json::from_slice(raw).unwrap_or(serde_json::Value::Null);
    proctoring_contracts::ocr::summary(&value)
        .to_string()
        .into_bytes()
}

// Preserve sequence numbers and acknowledgements, including rows copied
// from the original Tauri journal. Bound memory to one legacy row.
fn migrate_ocr(db: &Connection, table: &str) -> Result<(), JournalError> {
    let tx = db.unchecked_transaction()?;
    let mut read=tx.prepare(&format!("SELECT rowid,CAST(payload AS BLOB) FROM {table} WHERE kind='analysis.ocr' AND rowid>?1 ORDER BY rowid LIMIT 1"))?;
    let mut write = tx.prepare(&format!("UPDATE {table} SET payload=?1 WHERE rowid=?2"))?;
    let mut last = 0i64;
    while let Some((row, raw)) = read
        .query_row([last], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })
        .optional()?
    {
        let safe = ocr_bytes(&raw);
        if safe != raw {
            write.execute(params![safe, row])?;
        }
        last = row;
    }
    drop(read);
    drop(write);
    tx.commit()?;
    Ok(())
}

impl Journal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = path.as_ref();
        let media_root = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("proctoring-segments");
        Self::open_with_media_root(path, media_root)
    }

    pub fn open_with_media_root(
        path: impl AsRef<Path>,
        media_root: impl AsRef<Path>,
    ) -> Result<Self, JournalError> {
        let media_root = media_root.as_ref().to_path_buf();
        fs::create_dir_all(&media_root)?;
        if fs::symlink_metadata(&media_root)?.file_type().is_symlink() {
            return Err(JournalError::InvalidMetadata(
                "evidence directory must not be a symlink",
            ));
        }
        set_private_directory(&media_root)?;
        let media_root = fs::canonicalize(media_root)?;
        let path = path.as_ref();
        prepare_private_database(path)?;
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS sessions (
              id TEXT PRIMARY KEY, status TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0,
              recording_deadline INTEGER NOT NULL DEFAULT 0,
              upload_deadline INTEGER NOT NULL, created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS outbox (
              id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
              sequence INTEGER NOT NULL, kind TEXT NOT NULL, payload BLOB NOT NULL,
              occurred_at_ms INTEGER NOT NULL DEFAULT 0,
              created_at INTEGER NOT NULL DEFAULT (unixepoch()),
              acknowledged INTEGER NOT NULL DEFAULT 0,
              UNIQUE(session_id, sequence)
            );
            CREATE TABLE IF NOT EXISTS local_segments (
              object_id TEXT PRIMARY KEY,
              session_id TEXT NOT NULL REFERENCES sessions(id),
              source_id TEXT NOT NULL,
              segment_index INTEGER NOT NULL CHECK(segment_index >= 0),
              started_at_ms INTEGER NOT NULL CHECK(started_at_ms > 0),
              ended_at_ms INTEGER NOT NULL CHECK(ended_at_ms > started_at_ms),
              content_type TEXT NOT NULL,
              relative_path TEXT NOT NULL,
              size_bytes INTEGER,
              sha256 TEXT,
              content_md5 TEXT,
              state TEXT NOT NULL CHECK(state IN ('writing','interrupted','finalized','uploading','confirmed','deleted')),
              upload_attempts INTEGER NOT NULL DEFAULT 0,
              last_error TEXT,
              last_error_reason TEXT,
              receipt_json TEXT,
              confirmed_at INTEGER,
              created_at INTEGER NOT NULL DEFAULT (unixepoch()),
              updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
              UNIQUE(session_id, source_id, segment_index)
            );
            CREATE INDEX IF NOT EXISTS local_segments_pending
              ON local_segments(session_id, state, started_at_ms);
            CREATE TABLE IF NOT EXISTS local_upload_source_turn (
              session_id TEXT NOT NULL REFERENCES sessions(id),
              source_id TEXT NOT NULL,
              turn INTEGER NOT NULL,
              PRIMARY KEY(session_id,source_id)
            );
            CREATE TABLE IF NOT EXISTS local_coverage (
              id TEXT PRIMARY KEY,
              session_id TEXT NOT NULL REFERENCES sessions(id),
              source_id TEXT NOT NULL,
              started_at_ms INTEGER NOT NULL CHECK(started_at_ms > 0),
              ended_at_ms INTEGER NOT NULL CHECK(ended_at_ms > started_at_ms),
              state TEXT NOT NULL CHECK(state IN ('captured','gap','unavailable')),
              UNIQUE(session_id,source_id,started_at_ms,ended_at_ms,state)
            );
            CREATE TABLE IF NOT EXISTS local_manifests (
              session_id TEXT PRIMARY KEY REFERENCES sessions(id),
              manifest_id TEXT NOT NULL UNIQUE,
              object_ids_json TEXT NOT NULL,
              object_count INTEGER NOT NULL CHECK(object_count >= 0),
              sha256 TEXT NOT NULL,
              completed_at INTEGER NOT NULL,
              confirmed_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_manifest_proposals (
              session_id TEXT PRIMARY KEY REFERENCES sessions(id),
              manifest_id TEXT NOT NULL UNIQUE,
              request_json TEXT NOT NULL,
              sha256 TEXT NOT NULL,
              created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS local_submission_requests (
              session_id TEXT PRIMARY KEY REFERENCES sessions(id),
              retry_at INTEGER NOT NULL DEFAULT 0,
              last_error TEXT,
              last_error_reason TEXT
            );
            COMMIT;",
        )?;
        let has_occurred_at_ms: bool = {
            let mut statement = db.prepare("PRAGMA table_info(outbox)")?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            names.iter().any(|name| name == "occurred_at_ms")
        };
        if !has_occurred_at_ms {
            db.execute(
                "ALTER TABLE outbox ADD COLUMN occurred_at_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_recording_deadline: bool = {
            let mut statement = db.prepare("PRAGMA table_info(sessions)")?;
            let names = statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            names.iter().any(|name| name == "recording_deadline")
        };
        if !has_recording_deadline {
            db.execute(
                "ALTER TABLE sessions ADD COLUMN recording_deadline INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_media_profile: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('local_segments') WHERE name='media_profile')",
            [],
            |row| row.get(0),
        )?;
        if !has_media_profile {
            db.execute(
                "ALTER TABLE local_segments ADD COLUMN media_profile TEXT",
                [],
            )?;
        }
        let has_retry_at: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('local_segments') WHERE name='upload_retry_at')",
            [],
            |row| row.get(0),
        )?;
        if !has_retry_at {
            db.execute(
                "ALTER TABLE local_segments ADD COLUMN upload_retry_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        for (table, migration) in [
            (
                "local_segments",
                "ALTER TABLE local_segments ADD COLUMN last_error_reason TEXT",
            ),
            (
                "local_submission_requests",
                "ALTER TABLE local_submission_requests ADD COLUMN last_error_reason TEXT",
            ),
        ] {
            let has_reason: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name='last_error_reason')",
                [table],
                |row| row.get(0),
            )?;
            if !has_reason {
                db.execute(migration, [])?;
            }
        }
        // Background polling asks for due finalized objects repeatedly. Keep
        // retry scheduling indexed so old deferred rows do not force a scan
        // of the full evidence backlog on every poll.
        db.execute(
            "CREATE INDEX IF NOT EXISTS local_segments_upload_due
             ON local_segments(session_id,upload_retry_at,started_at_ms,source_id,segment_index)
             WHERE state='finalized'",
            [],
        )?;
        // Upgrade the original Tauri foundation journal in place. Its local
        // drafts and queued events remain visible after adopting client-core.
        let has_legacy_sessions: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_sessions')",
                [],
                |row| row.get(0),
            )?;
        if has_legacy_sessions {
            db.execute(
                "INSERT OR IGNORE INTO sessions(id,status,recording_deadline,upload_deadline,created_at) SELECT id,status,0,9223372036854775807,created_at FROM local_sessions",
                [],
            )?;
            let has_event_outbox: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='event_outbox')",
                [],
                |row| row.get(0),
            )?;
            if has_event_outbox {
                migrate_ocr(&db, "event_outbox")?;
                db.execute(
                    "INSERT OR IGNORE INTO outbox(id,session_id,sequence,kind,payload,created_at,acknowledged) SELECT id,session_id,sequence,kind,payload,created_at,acknowledged FROM event_outbox",
                    [],
                )?;
            }
        }
        db.execute(
            "UPDATE outbox SET occurred_at_ms=created_at*1000 WHERE occurred_at_ms=0",
            [],
        )?;
        migrate_ocr(&db, "outbox")?;
        let journal = Self {
            db,
            media_root,
            on_segment_ready: None,
            #[cfg(feature = "ci-fault-injection")]
            media_write_failure_after_bytes: None,
        };
        journal.recover_after_restart()?;
        Ok(journal)
    }

    /// Install a nonblocking wakeup called after a finalized object is committed.
    pub fn set_segment_ready_callback(&mut self, callback: impl Fn() + Send + Sync + 'static) {
        self.on_segment_ready = Some(Box::new(callback));
    }

    /// Inject one deterministic media-write failure for virtual-source CI.
    /// This seam is absent unless the explicit CI fault-injection feature is enabled.
    #[cfg(feature = "ci-fault-injection")]
    pub fn inject_media_write_failure_after_bytes(&mut self, bytes: u64) {
        self.media_write_failure_after_bytes = Some(bytes);
    }

    pub fn admit(
        &mut self,
        id: Uuid,
        recording_deadline: i64,
        upload_deadline: i64,
    ) -> Result<(), JournalError> {
        let inserted = self.db.execute(
            "INSERT INTO sessions(id,status,recording_deadline,upload_deadline,created_at) VALUES (?1,'admitted',?2,?3,unixepoch()) ON CONFLICT(id) DO NOTHING",
            params![id.to_string(), recording_deadline, upload_deadline],
        )?;
        if inserted == 1 {
            return Ok(());
        }

        // Admission retries may replay the exact server response, but may not
        // rewrite a session's binding or authoritative deadlines. In
        // particular, a stale local retry must never extend recording or
        // upload access after the server has already admitted the session.
        let existing_binding_matches: bool = self.db.query_row(
            "SELECT status='admitted' AND recording_deadline=?2 AND upload_deadline=?3 FROM sessions WHERE id=?1",
            params![id.to_string(), recording_deadline, upload_deadline],
            |row| row.get(0),
        )?;
        if !existing_binding_matches {
            return Err(JournalError::InvalidMetadata(
                "an existing session cannot be rebound or have its deadlines changed",
            ));
        }
        Ok(())
    }

    pub fn create_draft(
        &mut self,
        id: Uuid,
        created_at: i64,
    ) -> Result<LocalSession, JournalError> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO sessions(id,status,upload_deadline,created_at) VALUES(?1,'draft',9223372036854775807,?2)",
            params![id.to_string(), created_at],
        )?;
        tx.execute(
            "INSERT INTO outbox(id,session_id,sequence,kind,payload,occurred_at_ms,created_at) VALUES(?1,?2,1,'session.draft_created','{}',?3,?4)",
            params![Uuid::new_v4().to_string(), id.to_string(), created_at.saturating_mul(1_000), created_at],
        )?;
        tx.commit()?;
        Ok(LocalSession {
            id: id.to_string(),
            status: "draft".into(),
            created_at,
            recording_deadline: 0,
            upload_deadline: i64::MAX,
            pending_segments: 0,
            confirmed_segments: 0,
            waiting_retry_segments: 0,
            interrupted_segments: 0,
            last_upload_error: None,
            last_upload_reason: None,
            submission_requested: false,
        })
    }

    pub fn local_sessions(&self) -> Result<Vec<LocalSession>, JournalError> {
        let mut query = self.db.prepare(
            "SELECT s.id,s.status,s.created_at,s.recording_deadline,s.upload_deadline,
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state IN ('finalized','uploading')),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state IN ('confirmed','deleted')),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state='finalized' AND e.upload_retry_at>unixepoch()),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state='interrupted'),
                e.last_error,
                e.last_error_reason,
                EXISTS(SELECT 1 FROM local_submission_requests WHERE session_id=s.id AND s.status='admitted')
             FROM sessions s LEFT JOIN local_segments e ON e.object_id=(
                SELECT object_id FROM local_segments WHERE session_id=s.id AND last_error IS NOT NULL
                ORDER BY updated_at DESC,object_id LIMIT 1
             ) ORDER BY s.created_at DESC,s.id LIMIT 100",
        )?;
        let rows = query.query_map([], |row| {
            Ok(LocalSession {
                id: row.get(0)?,
                status: row.get(1)?,
                created_at: row.get(2)?,
                recording_deadline: row.get(3)?,
                upload_deadline: row.get(4)?,
                pending_segments: row.get(5)?,
                confirmed_segments: row.get(6)?,
                waiting_retry_segments: row.get(7)?,
                interrupted_segments: row.get(8)?,
                last_upload_error: row.get(9)?,
                last_upload_reason: read_failure_reason(row, 10)?,
                submission_requested: row.get(11)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn evidence_queue(&self, session_id: Uuid) -> Result<EvidenceQueue, JournalError> {
        Ok(self.db.query_row(
            "SELECT
               COALESCE((SELECT sum(size_bytes) FROM local_segments WHERE session_id=s.id AND state IN ('finalized','uploading')),0),
               COALESCE((SELECT sum(size_bytes) FROM local_segments WHERE session_id=s.id AND state IN ('confirmed','deleted')),0),
               (SELECT min(upload_retry_at) FROM local_segments WHERE session_id=s.id AND state='finalized' AND upload_retry_at>unixepoch()),
               EXISTS(SELECT 1 FROM local_submission_requests WHERE session_id=s.id AND s.status='admitted'),
               EXISTS(SELECT 1 FROM local_manifest_proposals WHERE session_id=s.id AND s.status='admitted'),
               r.last_error,r.last_error_reason
             FROM sessions s LEFT JOIN local_submission_requests r ON r.session_id=s.id AND s.status='admitted'
             WHERE s.id=?1",
            [session_id.to_string()],
            |row| Ok(EvidenceQueue {
                pending_bytes: row.get(0)?,
                confirmed_bytes: row.get(1)?,
                next_retry_at: row.get(2)?,
                submission_requested: row.get(3)?,
                submission_locked: row.get(4)?,
                submission_error: row.get(5)?,
                submission_error_reason: read_failure_reason(row, 6)?,
            }),
        )?)
    }

    pub fn session_sync_state(
        &self,
        session_id: Uuid,
    ) -> Result<Option<(String, i64)>, JournalError> {
        self.db
            .query_row(
                "SELECT status,upload_deadline FROM sessions WHERE id=?1",
                [session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn has_queued_submissions(&self) -> Result<bool, JournalError> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_submission_requests r JOIN sessions s ON s.id=r.session_id
             WHERE s.status='admitted' AND s.upload_deadline>unixepoch())",
            [], |row| row.get(0),
        )?)
    }

    pub fn retry_session_uploads(&mut self, session_id: Uuid) -> Result<(), JournalError> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE local_segments SET upload_retry_at=0 WHERE session_id=?1 AND state='finalized'",
            [session_id.to_string()],
        )?;
        tx.execute(
            "UPDATE local_submission_requests SET retry_at=0,last_error=NULL,last_error_reason=NULL WHERE session_id=?1",
            [session_id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_submission_requested(
        &self,
        session_id: Uuid,
        requested: bool,
    ) -> Result<(), JournalError> {
        if requested {
            self.db.execute(
                "INSERT INTO local_submission_requests(session_id) VALUES(?1)
                 ON CONFLICT(session_id) DO UPDATE SET retry_at=0,last_error=NULL,last_error_reason=NULL",
                [session_id.to_string()],
            )?;
        } else {
            self.db.execute(
                "DELETE FROM local_submission_requests WHERE session_id=?1",
                [session_id.to_string()],
            )?;
        }
        Ok(())
    }

    pub fn next_ready_submission(&self) -> Result<Option<Uuid>, JournalError> {
        self.db.query_row(
            "SELECT r.session_id FROM local_submission_requests r JOIN sessions s ON s.id=r.session_id
             WHERE s.status='admitted' AND s.upload_deadline>unixepoch() AND r.retry_at<=unixepoch()
               AND NOT EXISTS (SELECT 1 FROM local_segments WHERE session_id=s.id AND state IN ('writing','finalized','uploading'))
             ORDER BY r.retry_at,s.created_at,s.id LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        ).optional()?.map(|id| parse_uuid(&id)).transpose()
    }

    pub fn defer_submission(&self, session_id: Uuid, message: &str) -> Result<(), JournalError> {
        self.defer_submission_with_reason(session_id, message, FailureReason::SubmissionFailed)
    }

    pub fn defer_submission_with_reason(
        &self,
        session_id: Uuid,
        message: &str,
        reason: FailureReason,
    ) -> Result<(), JournalError> {
        self.db.execute(
            "UPDATE local_submission_requests SET retry_at=unixepoch()+30,last_error=?2,last_error_reason=?3 WHERE session_id=?1",
            params![session_id.to_string(), message.chars().take(1000).collect::<String>(), serde_json::to_string(&reason)?],
        )?;
        Ok(())
    }

    /// Return every completed session so startup can retry receipt-gated
    /// credential cleanup after a crash between confirmation and keyring
    /// deletion. The UI's recent-session limit must not limit cleanup.
    pub fn completed_session_ids(&self) -> Result<Vec<String>, JournalError> {
        let mut query = self
            .db
            .prepare("SELECT id FROM sessions WHERE status='completed' ORDER BY created_at,id")?;
        let rows = query.query_map([], |row| row.get(0))?;
        rows.collect::<Result<Vec<String>, _>>().map_err(Into::into)
    }

    /// Return every session that may still need background synchronization.
    /// The UI list is intentionally capped, but applying that cap to the
    /// scheduler can permanently starve older admitted recordings.
    pub fn active_sync_sessions(&self) -> Result<Vec<LocalSession>, JournalError> {
        let mut query = self.db.prepare(
            "SELECT s.id,s.status,s.created_at,s.recording_deadline,s.upload_deadline,
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state IN ('finalized','uploading')),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state IN ('confirmed','deleted')),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state='finalized' AND e.upload_retry_at>unixepoch()),
                (SELECT count(*) FROM local_segments e WHERE e.session_id=s.id AND e.state='interrupted'),
                e.last_error,
                e.last_error_reason,
                EXISTS(SELECT 1 FROM local_submission_requests WHERE session_id=s.id AND s.status='admitted')
             FROM sessions s LEFT JOIN local_segments e ON e.object_id=(
                SELECT object_id FROM local_segments WHERE session_id=s.id AND last_error IS NOT NULL
                ORDER BY updated_at DESC,object_id LIMIT 1
             ) WHERE s.status IN ('admitted','recording','uploading')
             ORDER BY s.created_at,s.id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(LocalSession {
                id: row.get(0)?,
                status: row.get(1)?,
                created_at: row.get(2)?,
                recording_deadline: row.get(3)?,
                upload_deadline: row.get(4)?,
                pending_segments: row.get(5)?,
                confirmed_segments: row.get(6)?,
                waiting_retry_segments: row.get(7)?,
                interrupted_segments: row.get(8)?,
                last_upload_error: row.get(9)?,
                last_upload_reason: read_failure_reason(row, 10)?,
                submission_requested: row.get(11)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn queued_event_count(&self) -> Result<i64, JournalError> {
        self.db
            .query_row(
                "SELECT count(*) FROM outbox WHERE acknowledged=0",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// Aggregate upload totals across the full local journal, independent of
    /// the UI's paginated session list.
    pub fn upload_totals(&self) -> Result<(i64, i64), JournalError> {
        self.db
            .query_row(
                "SELECT
                    COALESCE(sum(CASE WHEN state IN ('finalized','uploading') THEN 1 ELSE 0 END),0),
                    COALESCE(sum(CASE WHEN state IN ('confirmed','deleted') THEN 1 ELSE 0 END),0)
                 FROM local_segments",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(Into::into)
    }

    pub fn pending_events(&self, limit: u32) -> Result<Vec<QueuedEvent>, JournalError> {
        let limit = limit.clamp(1, 500) as i64;
        let mut query = self.db.prepare(
            "SELECT id,session_id,sequence,kind,CAST(payload AS TEXT),created_at FROM outbox WHERE acknowledged=0 ORDER BY created_at,session_id,sequence LIMIT ?1",
        )?;
        let rows = query.query_map([limit], |row| {
            let payload: String = row.get(4)?;
            Ok(QueuedEvent {
                id: row.get(0)?,
                session_id: row.get(1)?,
                sequence: row.get(2)?,
                kind: row.get(3)?,
                payload: serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null),
                created_at: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Read the ordered server-event batch for one admitted session. Event
    /// sequence numbers are stable across retries and restart recovery.
    pub fn pending_session_events(
        &self,
        session_id: Uuid,
        limit: u32,
    ) -> Result<Vec<SessionEvent>, JournalError> {
        let limit = limit.clamp(1, 100) as i64;
        let mut query = self.db.prepare(
            "SELECT sequence,kind,CAST(payload AS TEXT),occurred_at_ms FROM outbox WHERE session_id=?1 AND acknowledged=0 ORDER BY sequence LIMIT ?2",
        )?;
        let rows = query
            .query_map(params![session_id.to_string(), limit], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let acknowledged_through: i64 = self.db.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM outbox WHERE session_id=?1 AND acknowledged=1",
            [session_id.to_string()],
            |row| row.get(0),
        )?;
        if rows
            .first()
            .is_some_and(|(sequence, _, _, _)| *sequence != acknowledged_through + 1)
        {
            return Err(JournalError::InvalidMetadata(
                "pending session event sequence has a gap",
            ));
        }
        rows.into_iter()
            .map(|(sequence, kind, payload, occurred_at_ms)| {
                Ok(SessionEvent {
                    sequence,
                    kind,
                    occurred_at_ms,
                    payload: serde_json::from_str(&payload)?,
                })
            })
            .collect()
    }

    /// Persist acknowledgement only after the service confirms a sequence that
    /// exists in this session's local outbox.
    pub fn acknowledge_session_events(
        &mut self,
        session_id: Uuid,
        through_sequence: i64,
    ) -> Result<(), JournalError> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE session_id=?1 AND sequence=?2)",
            params![session_id.to_string(), through_sequence],
            |row| row.get(0),
        )?;
        if through_sequence <= 0 || !exists {
            return Err(JournalError::InvalidMetadata(
                "server acknowledged a sequence not present in the local outbox",
            ));
        }
        self.db.execute(
            "UPDATE outbox SET acknowledged=1 WHERE session_id=?1 AND sequence<=?2",
            params![session_id.to_string(), through_sequence],
        )?;
        Ok(())
    }

    pub fn append_event(
        &mut self,
        session_id: Uuid,
        sequence: i64,
        kind: &str,
        occurred_at_ms: i64,
        payload: &[u8],
    ) -> Result<(), JournalError> {
        let filtered;
        let payload = if kind == proctoring_contracts::ocr::EVENT {
            filtered = ocr_bytes(payload);
            filtered.as_slice()
        } else {
            payload
        };
        if occurred_at_ms <= 0 {
            return Err(JournalError::InvalidMetadata(
                "session event time must be a positive session timeline offset",
            ));
        }
        let tx = self.db.transaction()?;
        let existing: Option<(String, Vec<u8>, i64)> = tx
            .query_row(
                "SELECT kind,payload,occurred_at_ms FROM outbox WHERE session_id=?1 AND sequence=?2",
                params![session_id.to_string(), sequence],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((existing_kind, existing_payload, existing_time)) = existing {
            if existing_kind == kind
                && existing_payload == payload
                && existing_time == occurred_at_ms
            {
                tx.commit()?;
                return Ok(());
            }
            return Err(JournalError::EventConflict);
        }
        ensure_session_open(&tx, session_id)?;
        let last_sequence: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM outbox WHERE session_id=?1",
            [session_id.to_string()],
            |row| row.get(0),
        )?;
        if sequence != last_sequence + 1 {
            return Err(JournalError::InvalidMetadata(
                "session event sequences must be appended contiguously",
            ));
        }
        tx.execute(
            "INSERT INTO outbox(id,session_id,sequence,kind,payload,occurred_at_ms) VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                Uuid::new_v4().to_string(),
                session_id.to_string(),
                sequence,
                kind,
                payload,
                occurred_at_ms
            ],
        )?;
        tx.execute(
            "UPDATE sessions SET revision=revision+1 WHERE id=?1",
            [session_id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Append a locally generated event at the next durable sequence. The
    /// caller must serialize access to this Journal (the Tauri engine does so
    /// with its shared mutex); acknowledgement rows remain part of the local
    /// history and therefore do not rewind the sequence.
    pub fn append_event_next(
        &mut self,
        session_id: Uuid,
        kind: &str,
        occurred_at_ms: i64,
        payload: &[u8],
    ) -> Result<i64, JournalError> {
        let sequence: i64 = self.db.query_row(
            "SELECT COALESCE(MAX(sequence),0)+1 FROM outbox WHERE session_id=?1",
            [session_id.to_string()],
            |row| row.get(0),
        )?;
        self.append_event(session_id, sequence, kind, occurred_at_ms, payload)?;
        Ok(sequence)
    }

    /// Stream one finalized segment to a bounded temporary file. The file and
    /// parent directory are synced before it becomes visible as uploadable.
    /// Input is read in 64 KiB chunks; no segment-sized allocation is made.
    pub fn finalize_segment<R: Read>(
        &mut self,
        session_id: Uuid,
        object_id: Uuid,
        source_id: &str,
        segment_index: u64,
        started_at_ms: i64,
        ended_at_ms: i64,
        content_type: &str,
        mut input: R,
    ) -> Result<FinalizedSegment, JournalError> {
        validate_segment_metadata(
            source_id,
            segment_index,
            started_at_ms,
            ended_at_ms,
            content_type,
        )?;
        if let Some(existing) = self.segment_registration(object_id)? {
            if existing.session_id != session_id
                || existing.registration.source_id != source_id
                || existing.registration.segment_index != segment_index
                || existing.registration.started_at_ms != started_at_ms
                || existing.registration.ended_at_ms != ended_at_ms
                || existing.registration.content_type != content_type
                || self.segment_state(object_id)?.as_deref() != Some("finalized")
            {
                return Err(JournalError::SegmentConflict);
            }
            return Ok(existing);
        }
        if let Some(state) = self.segment_state(object_id)? {
            if !matches!(state.as_str(), "writing" | "interrupted") {
                return Err(JournalError::SegmentConflict);
            }
            let existing: Option<(String, String, i64, i64, i64, String, String)> = self
                .db
                .query_row(
                    "SELECT session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,relative_path FROM local_segments WHERE object_id=?1",
                    [object_id.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                existing_session,
                existing_source,
                existing_index,
                existing_start,
                existing_end,
                existing_type,
                relative_path,
            )) = existing
            else {
                return Err(JournalError::SegmentConflict);
            };
            if existing_session != session_id.to_string()
                || existing_source != source_id
                || existing_index != segment_index as i64
                || existing_start != started_at_ms
                || existing_end != ended_at_ms
                || existing_type != content_type
                || relative_path != format!("{object_id}.segment")
                || self.safe_media_path(&relative_path)?.exists()
            {
                return Err(JournalError::SegmentConflict);
            }
            // The caller has a separately finalized source file. It is safe to
            // resume this exact identity after discarding only the interrupted
            // journal copy; the source remains untouched until the retry is
            // durably registered below.
            let temp_path = self.media_root.join(format!(".{object_id}.part"));
            if temp_path.exists() {
                fs::remove_file(&temp_path)?;
                sync_directory(&self.media_root)?;
            }
            let tx = self.db.transaction()?;
            tx.execute(
                "DELETE FROM local_segments WHERE object_id=?1 AND state IN ('writing','interrupted')",
                [object_id.to_string()],
            )?;
            tx.commit()?;
        }
        ensure_session_open(&self.db, session_id)?;

        let final_name = format!("{object_id}.segment");
        let temp_name = format!(".{object_id}.part");
        let final_path = self.media_root.join(&final_name);
        let temp_path = self.media_root.join(&temp_name);
        {
            let tx = self.db.transaction()?;
            tx.execute(
                "INSERT INTO local_segments(object_id,session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,relative_path,state) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'writing')",
                params![
                    object_id.to_string(),
                    session_id.to_string(),
                    source_id,
                    segment_index as i64,
                    started_at_ms,
                    ended_at_ms,
                    content_type,
                    final_name,
                ],
            )?;
            tx.commit()?;
        }

        let mut file_options = OpenOptions::new();
        file_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file_options.mode(0o600);
        }
        let mut file = file_options.open(&temp_path)?;
        let mut sha = Sha256::new();
        let mut md5 = Md5::new();
        let mut size = 0u64;
        let mut buffer = [0u8; COPY_BUFFER_BYTES];
        #[cfg(feature = "ci-fault-injection")]
        let mut fail_after_bytes = self.media_write_failure_after_bytes.take();
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            #[cfg(feature = "ci-fault-injection")]
            let write_len = fail_after_bytes
                .as_mut()
                .map_or(read, |remaining| read.min(*remaining as usize));
            #[cfg(not(feature = "ci-fault-injection"))]
            let write_len = read;
            size = size
                .checked_add(write_len as u64)
                .ok_or(JournalError::SegmentTooLarge)?;
            if size > MAX_SEGMENT_BYTES {
                return Err(JournalError::SegmentTooLarge);
            }
            file.write_all(&buffer[..write_len])?;
            sha.update(&buffer[..write_len]);
            md5.update(&buffer[..write_len]);
            #[cfg(feature = "ci-fault-injection")]
            if let Some(remaining) = fail_after_bytes.as_mut() {
                *remaining = remaining.saturating_sub(write_len as u64);
                if write_len < read || *remaining == 0 {
                    return Err(io::Error::other("injected CI media storage pressure").into());
                }
            }
        }
        if size == 0 {
            return Err(JournalError::InvalidMetadata("segment must not be empty"));
        }
        file.sync_all()?;
        drop(file);
        // Persist the profile before the rename so that recovery retains the
        // exact registration if the process stops between rename and commit.
        let is_fmp4 = match identify_fmp4(&temp_path, size, content_type) {
            Ok(is_fmp4) => is_fmp4,
            Err(error) => {
                self.db.execute(
                    "UPDATE local_segments SET state='interrupted',last_error='MP4 failed fMP4-v1 validation; source bytes preserved locally',updated_at=unixepoch() WHERE object_id=?1 AND state='writing'",
                    [object_id.to_string()],
                )?;
                return Err(error);
            }
        };
        if is_fmp4 {
            self.db.execute(
                "UPDATE local_segments SET media_profile=?2 WHERE object_id=?1 AND state='writing'",
                params![object_id.to_string(), proctoring_contracts::fmp4::PROFILE],
            )?;
        }
        fs::rename(&temp_path, &final_path)?;
        sync_directory(&self.media_root)?;
        let sha256 = hex::encode(sha.finalize());
        let content_md5 = STANDARD.encode(md5.finalize());
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE local_segments SET size_bytes=?2,sha256=?3,content_md5=?4,state='finalized',updated_at=unixepoch() WHERE object_id=?1 AND state='writing'",
            params![object_id.to_string(), size as i64, sha256, content_md5],
        )?;
        tx.commit()?;
        if let Some(notify) = &self.on_segment_ready {
            notify();
        }
        self.segment_registration(object_id)?
            .ok_or(JournalError::SegmentNotFound)
    }

    /// Records captured, missing, or unavailable source intervals. Exact
    /// retries are idempotent and never collapse gaps into captured coverage.
    pub fn record_coverage(
        &mut self,
        session_id: Uuid,
        range: &CoverageRange,
    ) -> Result<(), JournalError> {
        if range.source_id.is_empty()
            || range.source_id.len() > 128
            || range.started_at_ms <= 0
            || range.ended_at_ms <= range.started_at_ms
        {
            return Err(JournalError::InvalidMetadata("coverage range is invalid"));
        }
        ensure_session_open(&self.db, session_id)?;
        let state = match range.state {
            proctoring_contracts::CoverageState::Captured => "captured",
            proctoring_contracts::CoverageState::Pending => "pending",
            proctoring_contracts::CoverageState::Gap => "gap",
            proctoring_contracts::CoverageState::Unavailable => "unavailable",
        };
        self.db.execute(
            "INSERT INTO local_coverage(id,session_id,source_id,started_at_ms,ended_at_ms,state) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,source_id,started_at_ms,ended_at_ms,state) DO NOTHING",
            params![Uuid::new_v4().to_string(), session_id.to_string(), range.source_id, range.started_at_ms, range.ended_at_ms, state],
        )?;
        Ok(())
    }

    pub fn coverage_ranges(&self, session_id: Uuid) -> Result<Vec<CoverageRange>, JournalError> {
        let mut query = self.db.prepare(
            "SELECT source_id,started_at_ms,ended_at_ms,state FROM local_coverage WHERE session_id=?1 ORDER BY source_id,started_at_ms,ended_at_ms",
        )?;
        let rows = query.query_map([session_id.to_string()], |row| {
            let state: String = row.get(3)?;
            Ok(CoverageRange {
                source_id: row.get(0)?,
                started_at_ms: row.get(1)?,
                ended_at_ms: row.get(2)?,
                state: match state.as_str() {
                    "captured" => proctoring_contracts::CoverageState::Captured,
                    "pending" => proctoring_contracts::CoverageState::Pending,
                    "gap" => proctoring_contracts::CoverageState::Gap,
                    _ => proctoring_contracts::CoverageState::Unavailable,
                },
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn pending_uploads(&self, session_id: Uuid) -> Result<Vec<FinalizedSegment>, JournalError> {
        self.pending_uploads_limit(session_id, usize::MAX)
    }

    /// Read only the next bounded upload batch. Background sync runs while a
    /// recording is active, so a long-running or disconnected session must not
    /// materialize its entire accumulated evidence queue in memory on every
    /// poll.
    pub fn pending_uploads_limit(
        &self,
        session_id: Uuid,
        limit: usize,
    ) -> Result<Vec<FinalizedSegment>, JournalError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut query = self.db.prepare(
            "SELECT object_id FROM local_segments WHERE session_id=?1 AND state IN ('finalized','uploading') ORDER BY started_at_ms,source_id,segment_index LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = query.query_map(params![session_id.to_string(), limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| {
            let id = parse_uuid(&row?)?;
            self.segment_registration(id)?
                .ok_or(JournalError::SegmentNotFound)
        })
        .collect()
    }

    pub(crate) fn ready_uploads(
        &self,
        session_id: Uuid,
        limit: usize,
    ) -> Result<Vec<FinalizedSegment>, JournalError> {
        let mut query = self.db.prepare(
            "SELECT object_id FROM (
                SELECT e.object_id,e.started_at_ms,e.source_id,e.segment_index,COALESCE(t.turn,0) AS turn,
                       ROW_NUMBER() OVER (PARTITION BY e.source_id ORDER BY e.started_at_ms,e.segment_index) AS source_rank
                FROM local_segments e
                LEFT JOIN local_upload_source_turn t ON t.session_id=e.session_id AND t.source_id=e.source_id
                WHERE e.session_id=?1 AND e.state='finalized' AND e.upload_retry_at<=unixepoch()
             ) ORDER BY source_rank,turn,started_at_ms,source_id,segment_index LIMIT ?2",
        )?;
        let rows = query.query_map(
            params![
                session_id.to_string(),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| {
            self.segment_registration(parse_uuid(&row?)?)?
                .ok_or(JournalError::SegmentNotFound)
        })
        .collect()
    }

    /// Return every durably registered segment for a session, including
    /// confirmed or deleted rows. Capture runtimes use this to continue source
    /// segment indices after a process restart without reusing an index.
    pub fn session_segments(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<FinalizedSegment>, JournalError> {
        let mut query = self.db.prepare(
            "SELECT object_id FROM local_segments WHERE session_id=?1 AND state IN ('finalized','uploading','confirmed','deleted') ORDER BY source_id,segment_index",
        )?;
        let rows = query.query_map([session_id.to_string()], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            let id = parse_uuid(&row?)?;
            self.segment_registration(id)?
                .ok_or(JournalError::SegmentNotFound)
        })
        .collect()
    }

    /// Check whether an exact sequenced event payload was already committed.
    /// This supports recovery code that must finish adjacent durable writes
    /// without emitting the same factual event twice after a crash.
    pub fn event_exists_exact(
        &self,
        session_id: Uuid,
        kind: &str,
        occurred_at_ms: i64,
        payload: &[u8],
    ) -> Result<bool, JournalError> {
        let filtered;
        let payload = if kind == proctoring_contracts::ocr::EVENT {
            filtered = ocr_bytes(payload);
            filtered.as_slice()
        } else {
            payload
        };
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE session_id=?1 AND kind=?2 AND occurred_at_ms=?3 AND payload=?4)",
                params![session_id.to_string(), kind, occurred_at_ms, payload],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn latest_event_time_ms(&self, session_id: Uuid) -> Result<i64, JournalError> {
        self.db
            .query_row(
                "SELECT COALESCE(MAX(occurred_at_ms),0) FROM outbox WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn mark_upload_started(&mut self, object_id: Uuid) -> Result<u32, JournalError> {
        let tx = self.db.transaction()?;
        let updated = tx.execute(
            "UPDATE local_segments SET state='uploading',upload_attempts=upload_attempts+1,last_error=NULL,last_error_reason=NULL,updated_at=unixepoch() WHERE object_id=?1 AND state IN ('finalized','uploading')",
            [object_id.to_string()],
        )?;
        if updated == 0 {
            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM local_segments WHERE object_id=?1",
                    [object_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            return if state.is_none() {
                Err(JournalError::SegmentNotFound)
            } else {
                Err(JournalError::SegmentNotFinalized)
            };
        }
        tx.execute(
            "INSERT INTO local_upload_source_turn(session_id,source_id,turn)
             SELECT session_id,source_id,
                    (SELECT COALESCE(MAX(t.turn),0)+1 FROM local_upload_source_turn t WHERE t.session_id=e.session_id)
             FROM local_segments e WHERE e.object_id=?1
             ON CONFLICT(session_id,source_id) DO UPDATE SET turn=excluded.turn",
            [object_id.to_string()],
        )?;
        let attempts: u32 = tx.query_row(
            "SELECT upload_attempts FROM local_segments WHERE object_id=?1",
            [object_id.to_string()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(attempts)
    }

    #[cfg(unix)]
    pub(crate) fn defer_managed(&mut self, object_id: Uuid) -> Result<(), JournalError> {
        let updated=self.db.execute("UPDATE local_segments SET state='finalized',last_error=NULL,last_error_reason=NULL,upload_retry_at=unixepoch()+10,updated_at=unixepoch() WHERE object_id=?1 AND state='uploading'",[object_id.to_string()])?;
        if updated != 1 {
            return Err(JournalError::SegmentNotFound);
        }
        Ok(())
    }

    pub fn record_upload_failure(
        &mut self,
        object_id: Uuid,
        error: &str,
    ) -> Result<(), JournalError> {
        self.record_upload_failure_with_reason(object_id, error, FailureReason::UploadFailed)
    }

    pub fn record_upload_failure_with_reason(
        &mut self,
        object_id: Uuid,
        error: &str,
        reason: FailureReason,
    ) -> Result<(), JournalError> {
        let updated = self.db.execute(
            "UPDATE local_segments SET state='finalized',last_error=?2,last_error_reason=?3,upload_retry_at=unixepoch()+MIN(300,(1 << MIN(upload_attempts,8))+(abs(unicode(substr(object_id,1,1))) % 4)),updated_at=unixepoch() WHERE object_id=?1 AND state='uploading'",
            params![object_id.to_string(), error.chars().take(1000).collect::<String>(), serde_json::to_string(&reason)?],
        )?;
        if updated == 0 {
            return Err(JournalError::SegmentNotFound);
        }
        Ok(())
    }

    /// Persist the server's checksum-confirmed receipt before considering the
    /// local object confirmed. Duplicate identical receipts are idempotent.
    pub fn confirm_upload(&mut self, receipt: &EvidenceReceipt) -> Result<(), JournalError> {
        if !matches!(&receipt.state, EvidenceState::Verified) {
            return Err(JournalError::ReceiptMismatch);
        }
        let receipt_json = serde_json::to_string(receipt)
            .map_err(|_| JournalError::InvalidMetadata("receipt is not serializable"))?;
        let tx = self.db.transaction()?;
        let row = tx
            .query_row(
                "SELECT sha256,size_bytes,state,receipt_json FROM local_segments WHERE object_id=?1",
                [receipt.object_id.to_string()],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)),
            )
            .optional()?
            .ok_or(JournalError::SegmentNotFound)?;
        if row.2 == "confirmed" || row.2 == "deleted" {
            if row.3.as_deref() != Some(receipt_json.as_str()) {
                return Err(JournalError::ReceiptMismatch);
            }
            tx.commit()?;
            return Ok(());
        }
        if row.0.as_deref() != Some(receipt.sha256.as_str())
            || row.1 != Some(receipt.size_bytes as i64)
        {
            return Err(JournalError::ReceiptMismatch);
        }
        tx.execute(
            "UPDATE local_segments SET state='confirmed',receipt_json=?2,confirmed_at=COALESCE(?3,unixepoch()),last_error=NULL,last_error_reason=NULL,updated_at=unixepoch() WHERE object_id=?1 AND state IN ('finalized','uploading')",
            params![receipt.object_id.to_string(), receipt_json, receipt.verified_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Save the completed server manifest receipt only after every manifest
    /// object has a matching durable server receipt and no finalized upload is
    /// omitted. Interrupted temporary files remain untouched and are not
    /// silently represented as captured evidence.
    pub fn confirm_manifest(
        &mut self,
        session_id: Uuid,
        receipt: &SessionManifestReceipt,
        expected_object_ids: &[Uuid],
    ) -> Result<(), JournalError> {
        if receipt.capture_status != "complete" || receipt.storage_status != "complete" {
            return Err(JournalError::ManifestMismatch);
        }
        let mut expected = expected_object_ids.to_vec();
        expected.sort_unstable();
        expected.dedup();
        if expected.len() != expected_object_ids.len()
            || expected.len() != receipt.object_count as usize
        {
            return Err(JournalError::ManifestMismatch);
        }
        let expected_json =
            serde_json::to_string(&expected.iter().map(Uuid::to_string).collect::<Vec<_>>())
                .map_err(|_| JournalError::ManifestMismatch)?;
        let tx = self.db.transaction()?;
        let proposal: Option<(String, String)> = tx
            .query_row(
                "SELECT request_json,sha256 FROM local_manifest_proposals WHERE session_id=?1",
                [session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((request_json, proposal_sha256)) = proposal else {
            return Err(JournalError::ManifestMismatch);
        };
        let proposal: SessionManifestRequest =
            serde_json::from_str(&request_json).map_err(|_| JournalError::ManifestMismatch)?;
        if proposal.manifest_id != receipt.manifest_id
            || proposal.expected_object_ids != expected
            || proposal_sha256 != receipt.manifest_sha256
        {
            return Err(JournalError::ManifestMismatch);
        }
        if let Some(existing) = tx
            .query_row(
                "SELECT manifest_id,object_ids_json,object_count,sha256 FROM local_manifests WHERE session_id=?1",
                [session_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u32>(2)?, row.get::<_, String>(3)?)),
            )
            .optional()?
        {
            if existing.0 != receipt.manifest_id.to_string()
                || existing.1 != expected_json
                || existing.2 != receipt.object_count
                || existing.3 != receipt.manifest_sha256
            {
                return Err(JournalError::ManifestMismatch);
            }
            tx.execute(
                "UPDATE sessions SET status='completed',revision=revision+1 WHERE id=?1 AND status<>'completed'",
                [session_id.to_string()],
            )?;
            tx.commit()?;
            return Ok(());
        }
        let mut query = tx.prepare(
            "SELECT object_id,state FROM local_segments WHERE session_id=?1 AND state IN ('confirmed','finalized','uploading') ORDER BY object_id",
        )?;
        let rows = query.query_map([session_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let local = rows.collect::<Result<Vec<_>, _>>()?;
        drop(query);
        let confirmed_ids: Vec<String> = local
            .iter()
            .filter(|(_, state)| state == "confirmed")
            .map(|(id, _)| id.clone())
            .collect();
        let active_unconfirmed = local.iter().any(|(_, state)| state != "confirmed");
        let expected_strings: Vec<String> = expected.iter().map(Uuid::to_string).collect();
        if active_unconfirmed || confirmed_ids != expected_strings {
            return Err(JournalError::ManifestMismatch);
        }
        for object_id in &expected {
            let found: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_segments WHERE session_id=?1 AND object_id=?2 AND state='confirmed')",
                params![session_id.to_string(), object_id.to_string()],
                |row| row.get(0),
            )?;
            if !found {
                return Err(JournalError::ManifestMismatch);
            }
        }
        tx.execute(
            "INSERT INTO local_manifests(session_id,manifest_id,object_ids_json,object_count,sha256,completed_at,confirmed_at) VALUES(?1,?2,?3,?4,?5,?6,unixepoch())",
            params![session_id.to_string(), receipt.manifest_id.to_string(), expected_json, receipt.object_count, receipt.manifest_sha256, receipt.completed_at],
        )?;
        tx.execute(
            "UPDATE sessions SET status='completed',revision=revision+1 WHERE id=?1 AND status<>'completed'",
            [session_id.to_string()],
        )?;
        tx.execute(
            "DELETE FROM local_submission_requests WHERE session_id=?1",
            [session_id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Read the locally confirmed immutable manifest after a server response
    /// has been durably validated. This supports retrying local cleanup without
    /// repeating uploads when cleanup itself was interrupted.
    pub fn confirmed_manifest_receipt(
        &self,
        session_id: Uuid,
    ) -> Result<Option<SessionManifestReceipt>, JournalError> {
        let row = self
            .db
            .query_row(
                "SELECT manifest_id,object_count,sha256,completed_at FROM local_manifests WHERE session_id=?1",
                [session_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        row.map(
            |(manifest_id, object_count, manifest_sha256, completed_at)| {
                Ok(SessionManifestReceipt {
                    manifest_id: parse_uuid(&manifest_id)?,
                    object_count,
                    manifest_sha256,
                    capture_status: "complete".into(),
                    storage_status: "complete".into(),
                    media_validation_status: "pending".into(),
                    review_status: "pending".into(),
                    completed_at,
                })
            },
        )
        .transpose()
    }

    /// Object IDs covered by a durably confirmed immutable manifest. Platform
    /// staging adapters use this allowlist for post-confirmation cleanup; an
    /// orphan or ambiguous staged artifact can never be removed by filename
    /// alone.
    pub fn confirmed_manifest_object_ids(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Uuid>, JournalError> {
        let manifest: Option<String> = self
            .db
            .query_row(
                "SELECT object_ids_json FROM local_manifests WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(manifest) = manifest else {
            return Err(JournalError::CleanupNotAuthorized);
        };
        let ids: Vec<String> = serde_json::from_str(&manifest)
            .map_err(|_| JournalError::InvalidMetadata("stored manifest is corrupt"))?;
        ids.iter().map(|id| parse_uuid(id)).collect()
    }

    /// Persist one immutable final-manifest request before sending it to the
    /// server. Repeated calls return the original request even after a lost
    /// response, so its idempotency key, object set, coverage, and event
    /// sequence cannot drift across retries.
    pub fn prepare_manifest(
        &mut self,
        session_id: Uuid,
        final_event_sequence: i64,
    ) -> Result<ManifestProposal, JournalError> {
        if let Some((request_json, sha256)) = self
            .db
            .query_row(
                "SELECT request_json,sha256 FROM local_manifest_proposals WHERE session_id=?1",
                [session_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            let request =
                serde_json::from_str(&request_json).map_err(|_| JournalError::ManifestMismatch)?;
            return Ok(ManifestProposal { request, sha256 });
        }
        if final_event_sequence < 0 {
            return Err(JournalError::ManifestMismatch);
        }
        if final_event_sequence != self.final_event_sequence(session_id)? {
            return Err(JournalError::ManifestMismatch);
        }
        let mut query = self.db.prepare(
            "SELECT object_id,state FROM local_segments WHERE session_id=?1 ORDER BY object_id",
        )?;
        let rows = query.query_map([session_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let local = rows.collect::<Result<Vec<_>, _>>()?;
        drop(query);
        if local.iter().any(|(_, state)| state != "confirmed") {
            return Err(JournalError::ManifestMismatch);
        }
        let mut expected_object_ids = local
            .iter()
            .map(|(id, _)| parse_uuid(id))
            .collect::<Result<Vec<_>, _>>()?;
        expected_object_ids.sort_unstable();
        let mut coverage = self.coverage_ranges(session_id)?;
        coverage.sort_by_key(|range| {
            (
                range.source_id.clone(),
                range.started_at_ms,
                range.ended_at_ms,
                format!("{:?}", range.state),
            )
        });
        if coverage.is_empty() {
            return Err(JournalError::ManifestMismatch);
        }
        let request = SessionManifestRequest {
            manifest_id: Uuid::new_v4(),
            expected_object_ids,
            coverage,
            final_event_sequence,
        };
        let sha256 = manifest_request_sha256(&request)?;
        let request_json =
            serde_json::to_string(&request).map_err(|_| JournalError::ManifestMismatch)?;
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO local_manifest_proposals(session_id,manifest_id,request_json,sha256) VALUES(?1,?2,?3,?4)",
            params![session_id.to_string(), request.manifest_id.to_string(), request_json, sha256],
        )?;
        let (request_json, sha256) = tx.query_row(
            "SELECT request_json,sha256 FROM local_manifest_proposals WHERE session_id=?1",
            [session_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        tx.commit()?;
        let request =
            serde_json::from_str(&request_json).map_err(|_| JournalError::ManifestMismatch)?;
        Ok(ManifestProposal { request, sha256 })
    }

    /// Highest event sequence created locally for this session, used as the
    /// final-event boundary when preparing the immutable manifest request.
    pub fn final_event_sequence(&self, session_id: Uuid) -> Result<i64, JournalError> {
        self.db
            .query_row(
                "SELECT COALESCE(MAX(sequence),0) FROM outbox WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// Delete only receipt-confirmed media listed by a durably persisted
    /// completed server manifest. A crash during deletion is safe: the method
    /// is idempotent, and a missing file is accepted only under that manifest.
    pub fn cleanup_confirmed_segments(&mut self, session_id: Uuid) -> Result<usize, JournalError> {
        let manifest: Option<String> = self
            .db
            .query_row(
                "SELECT object_ids_json FROM local_manifests WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(manifest) = manifest else {
            return Err(JournalError::CleanupNotAuthorized);
        };
        let object_ids: Vec<String> = serde_json::from_str(&manifest)
            .map_err(|_| JournalError::InvalidMetadata("stored manifest is corrupt"))?;
        let mut removed = 0;
        for object_id in object_ids {
            let state: Option<String> = self
                .db
                .query_row(
                    "SELECT state FROM local_segments WHERE session_id=?1 AND object_id=?2",
                    params![session_id.to_string(), object_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(state) = state else {
                return Err(JournalError::ManifestMismatch);
            };
            if state == "deleted" {
                continue;
            }
            if state != "confirmed" {
                return Err(JournalError::CleanupNotAuthorized);
            }
            let final_path = self.final_path(parse_uuid(&object_id)?);
            match fs::remove_file(&final_path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            sync_directory(&self.media_root)?;
            self.db.execute(
                "UPDATE local_segments SET state='deleted',updated_at=unixepoch() WHERE session_id=?1 AND object_id=?2 AND state='confirmed'",
                params![session_id.to_string(), object_id],
            )?;
        }
        Ok(removed)
    }

    pub fn segment_receipt(&self, object_id: Uuid) -> Result<SegmentReceipt, JournalError> {
        self.db
            .query_row(
                "SELECT state,upload_attempts,last_error,receipt_json FROM local_segments WHERE object_id=?1",
                [object_id.to_string()],
                |row| {
                    Ok(SegmentReceipt {
                        object_id,
                        state: row.get(0)?,
                        upload_attempts: row.get(1)?,
                        last_error: row.get(2)?,
                        receipt_json: row.get(3)?,
                    })
                },
            )
            .optional()?
            .ok_or(JournalError::SegmentNotFound)
    }

    pub fn status_name(status: SessionStatus) -> &'static str {
        match status {
            SessionStatus::Admitted => "admitted",
            SessionStatus::Recording => "recording",
            SessionStatus::Uploading => "uploading",
            SessionStatus::Completed => "completed",
            SessionStatus::Revoked => "revoked",
        }
    }

    fn recover_after_restart(&self) -> Result<(), JournalError> {
        self.db.execute(
            "UPDATE local_segments SET state='finalized',updated_at=unixepoch() WHERE state='uploading'",
            [],
        )?;
        let mut query = self.db.prepare(
                "SELECT object_id,relative_path,session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type FROM local_segments WHERE state='writing'",
        )?;
        let rows = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(query);
        for (object_id, relative_path, _, _, _, _, _, content_type) in rows {
            let final_path = self.safe_media_path(&relative_path)?;
            if final_path.is_file() {
                let (size, sha, md5) = hash_file(&final_path)?;
                let is_fmp4 = match identify_fmp4(&final_path, size, &content_type) {
                    Ok(is_fmp4) => is_fmp4,
                    Err(_) => {
                        self.db.execute(
                            "UPDATE local_segments SET state='interrupted',last_error='recovered MP4 failed fMP4-v1 validation; source bytes preserved locally',updated_at=unixepoch() WHERE object_id=?1 AND state='writing'",
                            [&object_id],
                        )?;
                        continue;
                    }
                };
                if is_fmp4 {
                    self.db.execute(
                        "UPDATE local_segments SET media_profile=?2 WHERE object_id=?1 AND state='writing'",
                        params![object_id, proctoring_contracts::fmp4::PROFILE],
                    )?;
                }
                self.db.execute(
                    "UPDATE local_segments SET size_bytes=?2,sha256=?3,content_md5=?4,state='finalized',last_error=NULL,last_error_reason=NULL,updated_at=unixepoch() WHERE object_id=?1 AND state='writing'",
                    params![object_id, size as i64, sha, md5],
                )?;
            } else {
                // Preserve partial temp files for diagnostics/recovery. Do not
                // expose them to the uploader or silently delete evidence.
                let temp = self.media_root.join(format!(".{object_id}.part"));
                let message = if temp.exists() {
                    "interrupted before atomic finalization; partial file preserved"
                } else {
                    "write interrupted and neither final nor temporary file exists"
                };
                self.db.execute(
                    "UPDATE local_segments SET state='interrupted',last_error=?2,updated_at=unixepoch() WHERE object_id=?1 AND state='writing'",
                    params![object_id, message],
                )?;
            }
        }
        Ok(())
    }

    fn final_path(&self, object_id: Uuid) -> PathBuf {
        self.media_root.join(format!("{object_id}.segment"))
    }

    fn safe_media_path(&self, relative: &str) -> Result<PathBuf, JournalError> {
        if relative.contains('/') || relative.contains('\\') || relative == "." || relative == ".."
        {
            return Err(JournalError::InvalidMetadata("unsafe stored media path"));
        }
        Ok(self.media_root.join(relative))
    }

    fn segment_state(&self, object_id: Uuid) -> Result<Option<String>, JournalError> {
        self.db
            .query_row(
                "SELECT state FROM local_segments WHERE object_id=?1",
                [object_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    fn segment_registration(
        &self,
        object_id: Uuid,
    ) -> Result<Option<FinalizedSegment>, JournalError> {
        let row = self
            .db
            .query_row(
                "SELECT session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,size_bytes,sha256,content_md5,relative_path,media_profile FROM local_segments WHERE object_id=?1 AND state IN ('finalized','uploading','confirmed','deleted')",
                [object_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .optional()?;
        row.map(
            |(
                session_id,
                source_id,
                index,
                start,
                end,
                mime,
                size,
                sha,
                md5,
                relative,
                media_profile,
            )| {
                let registration = EvidenceRegistration {
                    object_id,
                    source_id,
                    segment_index: index as u64,
                    started_at_ms: start,
                    ended_at_ms: end,
                    size_bytes: size.unwrap_or_default() as u64,
                    content_type: mime,
                    media_profile,
                    sha256: sha.unwrap_or_default(),
                    content_md5: md5.unwrap_or_default(),
                };
                Ok(FinalizedSegment {
                    session_id: parse_uuid(&session_id)?,
                    registration,
                    path: self.safe_media_path(&relative)?,
                })
            },
        )
        .transpose()
    }
}

fn ensure_session_open(db: &Connection, session_id: Uuid) -> Result<(), JournalError> {
    let finalizing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM local_manifest_proposals WHERE session_id=?1)",
        [session_id.to_string()],
        |row| row.get(0),
    )?;
    if finalizing {
        return Err(JournalError::SessionFinalizing);
    }
    Ok(())
}

fn identify_fmp4(path: &Path, size: u64, content_type: &str) -> Result<bool, JournalError> {
    use proctoring_contracts::fmp4::{self, TrackKind};
    let kind = match content_type {
        "video/mp4" => TrackKind::Video,
        "audio/mp4" => TrackKind::Audio,
        _ => return Ok(false),
    };
    if size > fmp4::MAX_OBJECT_BYTES as u64 {
        return Err(JournalError::InvalidFmp4);
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(fmp4::MAX_OBJECT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    fmp4::validate(&bytes, kind).map_err(|_| JournalError::InvalidFmp4)?;
    Ok(true)
}

fn validate_segment_metadata(
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: &str,
) -> Result<(), JournalError> {
    if source_id.is_empty() || source_id.len() > 128 {
        return Err(JournalError::InvalidMetadata("source_id length is invalid"));
    }
    if segment_index > i64::MAX as u64 {
        return Err(JournalError::InvalidMetadata(
            "segment index is out of range",
        ));
    }
    if started_at_ms <= 0 || ended_at_ms <= started_at_ms {
        return Err(JournalError::InvalidMetadata(
            "segment time range is invalid",
        ));
    }
    if !matches!(
        content_type,
        "video/mp4" | "audio/mp4" | "application/json" | "application/octet-stream"
    ) {
        return Err(JournalError::InvalidMetadata("content_type is unsupported"));
    }
    Ok(())
}

fn manifest_request_sha256(request: &SessionManifestRequest) -> Result<String, JournalError> {
    let mut expected_object_ids = request.expected_object_ids.clone();
    expected_object_ids.sort_unstable();
    let mut coverage = request.coverage.clone();
    coverage.sort_by_key(|range| {
        (
            range.source_id.clone(),
            range.started_at_ms,
            range.ended_at_ms,
            format!("{:?}", range.state),
        )
    });
    let canonical = serde_json::to_vec(&serde_json::json!({
        "manifest_id": request.manifest_id,
        "expected_object_ids": expected_object_ids,
        "coverage": coverage,
        "final_event_sequence": request.final_event_sequence
    }))
    .map_err(|_| JournalError::ManifestMismatch)?;
    Ok(hex::encode(Sha256::digest(canonical)))
}

fn parse_uuid(value: &str) -> Result<Uuid, JournalError> {
    Uuid::parse_str(value).map_err(|_| JournalError::InvalidMetadata("stored UUID is invalid"))
}

fn hash_file(path: &Path) -> Result<(u64, String, String), JournalError> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut size = 0u64;
    let mut buffer = [0u8; COPY_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size = size
            .checked_add(read as u64)
            .ok_or(JournalError::SegmentTooLarge)?;
        if size > MAX_SEGMENT_BYTES {
            return Err(JournalError::SegmentTooLarge);
        }
        sha.update(&buffer[..read]);
        md5.update(&buffer[..read]);
    }
    if size == 0 {
        return Err(JournalError::InvalidMetadata("segment must not be empty"));
    }
    Ok((
        size,
        hex::encode(sha.finalize()),
        STANDARD.encode(md5.finalize()),
    ))
}

fn sync_directory(path: &Path) -> Result<(), JournalError> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn set_private_directory(path: &Path) -> Result<(), JournalError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_directory(_path: &Path) -> Result<(), JournalError> {
    Ok(())
}

#[cfg(unix)]
fn prepare_private_database(path: &Path) -> Result<(), JournalError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if path == Path::new(":memory:") {
        return Ok(());
    }
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(JournalError::InvalidMetadata(
            "database path must not be a symlink",
        ));
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn prepare_private_database(_path: &Path) -> Result<(), JournalError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Cursor,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TempDir(PathBuf);

    static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

    impl TempDir {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "proctoring-client-core-{}-{nonce}-{}",
                std::process::id(),
                NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn db(&self) -> PathBuf {
            self.0.join("client.sqlite3")
        }
        fn media(&self) -> PathBuf {
            self.0.join("media")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn admit(journal: &mut Journal, session_id: Uuid) {
        journal.admit(session_id, i64::MAX, i64::MAX).unwrap();
    }

    #[test]
    fn admission_retry_is_idempotent_and_cannot_change_authoritative_deadlines() {
        let dir = TempDir::new();
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let session_id = Uuid::new_v4();
        journal.admit(session_id, 100, 200).unwrap();
        journal.admit(session_id, 100, 200).unwrap();

        let changed_deadlines = journal.admit(session_id, 150, 250);
        assert!(matches!(
            changed_deadlines,
            Err(JournalError::InvalidMetadata(_))
        ));

        let sessions = journal.local_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].recording_deadline, 100);
        assert_eq!(sessions[0].upload_deadline, 200);
    }

    #[test]
    fn queued_submission_survives_restart_and_waits_for_confirmed_bytes() {
        let dir = TempDir::new();
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let session = Uuid::new_v4();
        let other = Uuid::new_v4();
        admit(&mut journal, session);
        admit(&mut journal, other);
        let object = Uuid::new_v4();
        let segment = finalize(&mut journal, session, object);
        let other_object = Uuid::new_v4();
        finalize(&mut journal, other, other_object);
        journal.mark_upload_started(object).unwrap();
        journal
            .record_upload_failure_with_reason(
                object,
                "Evidence storage refused access.",
                FailureReason::StorageStatus { status: 403 },
            )
            .unwrap();
        journal.mark_upload_started(other_object).unwrap();
        journal.db.execute(
            "UPDATE local_segments SET state='finalized',last_error='Legacy error',upload_retry_at=unixepoch()+60 WHERE object_id=?1",
            [other_object.to_string()],
        ).unwrap();
        journal.set_submission_requested(session, true).unwrap();
        drop(journal);

        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let sessions = journal.local_sessions().unwrap();
        let restored = sessions
            .iter()
            .find(|row| row.id == session.to_string())
            .unwrap();
        assert_eq!(
            restored.last_upload_reason,
            Some(FailureReason::StorageStatus { status: 403 })
        );
        assert_eq!(
            restored.last_upload_error.as_deref(),
            Some("Evidence storage refused access.")
        );
        let legacy = sessions
            .iter()
            .find(|row| row.id == other.to_string())
            .unwrap();
        assert_eq!(legacy.last_upload_reason, None);
        assert_eq!(legacy.last_upload_error.as_deref(), Some("Legacy error"));
        let waiting = journal.evidence_queue(session).unwrap();
        assert!(waiting.submission_requested);
        assert!(waiting.next_retry_at.is_some());
        assert_eq!(waiting.pending_bytes, segment.registration.size_bytes);
        assert_eq!(journal.next_ready_submission().unwrap(), None);
        assert!(journal.has_queued_submissions().unwrap());
        journal.retry_session_uploads(session).unwrap();
        assert!(
            journal
                .evidence_queue(session)
                .unwrap()
                .next_retry_at
                .is_none()
        );
        assert!(
            journal
                .evidence_queue(other)
                .unwrap()
                .next_retry_at
                .is_some()
        );
        journal.mark_upload_started(object).unwrap();
        journal.confirm_upload(&verified_receipt(&segment)).unwrap();
        let confirmed = journal.evidence_queue(session).unwrap();
        assert_eq!(confirmed.pending_bytes, 0);
        assert_eq!(confirmed.confirmed_bytes, segment.registration.size_bytes);
        assert_eq!(journal.next_ready_submission().unwrap(), Some(session));
        journal
            .defer_submission_with_reason(
                session,
                "Waiting for a server receipt.",
                FailureReason::PendingEvidence,
            )
            .unwrap();
        assert_eq!(journal.next_ready_submission().unwrap(), None);
        drop(journal);
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let queue = journal.evidence_queue(session).unwrap();
        assert_eq!(
            queue.submission_error_reason,
            Some(FailureReason::PendingEvidence)
        );
        assert_eq!(
            queue.submission_error.as_deref(),
            Some("Waiting for a server receipt.")
        );
        journal.retry_session_uploads(session).unwrap();
        assert_eq!(
            journal
                .evidence_queue(session)
                .unwrap()
                .submission_error_reason,
            None
        );
        assert_eq!(journal.next_ready_submission().unwrap(), Some(session));
        journal.set_submission_requested(session, false).unwrap();
        assert_eq!(journal.next_ready_submission().unwrap(), None);
    }

    #[test]
    fn background_sync_candidates_are_not_limited_to_the_newest_hundred_sessions() {
        let dir = TempDir::new();
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let session_ids = (0..105).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        for session_id in &session_ids {
            admit(&mut journal, *session_id);
        }
        journal
            .db
            .execute(
                "UPDATE sessions SET created_at=1 WHERE id=?1",
                [session_ids[0].to_string()],
            )
            .unwrap();
        let old_object = Uuid::new_v4();
        finalize(&mut journal, session_ids[0], old_object);

        let ui_sessions = journal.local_sessions().unwrap();
        assert_eq!(ui_sessions.len(), 100);
        assert!(
            !ui_sessions
                .iter()
                .any(|session| session.id == session_ids[0].to_string())
        );
        assert_eq!(journal.upload_totals().unwrap(), (1, 0));

        let sync_sessions = journal.active_sync_sessions().unwrap();
        assert_eq!(sync_sessions.len(), 105);
        assert!(
            sync_sessions
                .iter()
                .any(|session| session.id == session_ids[0].to_string())
        );
    }

    #[test]
    fn completed_session_cleanup_candidates_include_sessions_outside_the_ui_limit() {
        let dir = TempDir::new();
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        let session_ids = (0..105).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        for session_id in &session_ids {
            admit(&mut journal, *session_id);
        }
        journal
            .db
            .execute(
                "UPDATE sessions SET status='completed',created_at=1 WHERE id=?1",
                [session_ids[0].to_string()],
            )
            .unwrap();

        assert_eq!(journal.local_sessions().unwrap().len(), 100);
        assert_eq!(
            journal.completed_session_ids().unwrap(),
            vec![session_ids[0].to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_database_and_evidence_files_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let mut journal = Journal::open_with_media_root(dir.db(), dir.media()).unwrap();
        assert_eq!(
            fs::metadata(dir.db()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.media()).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let session_id = Uuid::new_v4();
        let object_id = Uuid::new_v4();
        admit(&mut journal, session_id);
        let segment = finalize(&mut journal, session_id, object_id);
        assert_eq!(
            fs::metadata(segment.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn finalize(journal: &mut Journal, session_id: Uuid, object_id: Uuid) -> FinalizedSegment {
        journal
            .finalize_segment(
                session_id,
                object_id,
                "display:1",
                0,
                1_000,
                31_000,
                "video/mp4",
                Cursor::new(video_fmp4_fixture().to_vec()),
            )
            .unwrap()
    }

    fn video_fmp4_fixture() -> &'static [u8] {
        include_bytes!("../../contracts/tests/fixtures/fmp4-video.mp4")
    }

    #[test]
    fn malformed_mp4_is_preserved_but_never_finalized_for_upload() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);

        assert!(matches!(
            journal.finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                2_000,
                "video/mp4",
                Cursor::new(b"not an MP4"),
            ),
            Err(JournalError::InvalidFmp4)
        ));
        assert_eq!(
            journal.segment_receipt(object).unwrap().state,
            "interrupted"
        );
        assert!(journal.pending_uploads(session).unwrap().is_empty());
        assert_eq!(
            fs::read(temp.media().join(format!(".{object}.part"))).unwrap(),
            b"not an MP4"
        );
    }

    fn verified_receipt(segment: &FinalizedSegment) -> EvidenceReceipt {
        EvidenceReceipt {
            object_id: segment.registration.object_id,
            state: EvidenceState::Verified,
            size_bytes: segment.registration.size_bytes,
            sha256: segment.registration.sha256.clone(),
            integrity_verification:
                proctoring_contracts::EvidenceIntegrityVerification::direct_provider_sha256(
                    segment.registration.sha256.clone(),
                ),
            verified_at: Some(1_700_000_000),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        }
    }

    fn manifest_receipt(proposal: &ManifestProposal, object_count: u32) -> SessionManifestReceipt {
        SessionManifestReceipt {
            manifest_id: proposal.request.manifest_id,
            object_count,
            manifest_sha256: proposal.sha256.clone(),
            capture_status: "complete".into(),
            storage_status: "complete".into(),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
            completed_at: 1_700_000_100,
        }
    }

    #[test]
    fn finalized_segment_is_atomic_hashed_and_restart_recoverable() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let saved = finalize(&mut journal, session, object);
        assert_eq!(
            saved.registration.size_bytes,
            video_fmp4_fixture().len() as u64
        );
        assert_eq!(
            saved.registration.sha256,
            hex::encode(Sha256::digest(video_fmp4_fixture()))
        );
        assert_eq!(fs::read(&saved.path).unwrap(), video_fmp4_fixture());
        assert_eq!(journal.session_segments(session).unwrap().len(), 1);
        assert!(journal.session_segments(session).unwrap()[0].path.exists());
        journal.mark_upload_started(object).unwrap();
        drop(journal);

        let recovered = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        assert_eq!(
            recovered.segment_receipt(object).unwrap().state,
            "finalized"
        );
        assert_eq!(recovered.pending_uploads(session).unwrap().len(), 1);
        assert!(saved.path.exists());
    }

    #[test]
    fn scheduled_upload_rotates_sources_and_skips_deferred_work() {
        let temp = TempDir::new();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        let session = Uuid::new_v4();
        journal.admit(session, 1_000, 2_000).unwrap();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let other = Uuid::new_v4();
        for (id, source, index, start) in [
            (first, "display:1", 0, 1),
            (second, "display:1", 1, 31),
            (other, "display:2", 0, 61),
        ] {
            journal
                .finalize_segment(
                    session,
                    id,
                    source,
                    index,
                    start,
                    start + 30,
                    "application/octet-stream",
                    Cursor::new(b"old format fixture"),
                )
                .unwrap();
        }
        assert_eq!(
            journal.ready_uploads(session, 1).unwrap()[0]
                .registration
                .object_id,
            first
        );
        journal.mark_upload_started(first).unwrap();
        journal.record_upload_failure(first, "test error").unwrap();
        assert_eq!(
            journal.ready_uploads(session, 1).unwrap()[0]
                .registration
                .object_id,
            other
        );
        journal.mark_upload_started(other).unwrap();
        assert_eq!(
            journal.ready_uploads(session, 1).unwrap()[0]
                .registration
                .object_id,
            second
        );
        assert_eq!(
            journal.local_sessions().unwrap()[0].waiting_retry_segments,
            1
        );
    }

    #[test]
    fn bounded_pending_upload_query_returns_only_the_next_ordered_page() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);

        let mut objects = Vec::new();
        for index in 0..4 {
            let object = Uuid::new_v4();
            journal
                .finalize_segment(
                    session,
                    object,
                    "camera:1",
                    index,
                    1_000 + index as i64 * 30_000,
                    31_000 + index as i64 * 30_000,
                    "application/octet-stream",
                    Cursor::new(vec![index as u8 + 1]),
                )
                .unwrap();
            objects.push(object);
        }

        let page = journal.pending_uploads_limit(session, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(
            page.iter()
                .map(|segment| segment.registration.object_id)
                .collect::<Vec<_>>(),
            objects[..2]
        );
        assert!(
            journal
                .pending_uploads_limit(session, 0)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn repeated_finalize_reuses_the_original_segment_and_never_overwrites_it() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let first = finalize(&mut journal, session, object);
        let retry = journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                31_000,
                "video/mp4",
                Cursor::new(b"different retry bytes".to_vec()),
            )
            .unwrap();
        assert_eq!(retry.registration.sha256, first.registration.sha256);
        assert_eq!(retry.path, first.path);
        assert_eq!(fs::read(retry.path).unwrap(), video_fmp4_fixture());
    }

    #[test]
    fn finalized_external_source_can_resume_an_interrupted_journal_copy() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        journal.db.execute(
            "INSERT INTO local_segments(object_id,session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,relative_path,state) VALUES(?1,?2,'display:1',0,1000,2000,'application/octet-stream',?3,'interrupted')",
            params![object.to_string(), session.to_string(), format!("{object}.segment")],
        ).unwrap();
        fs::write(
            temp.media().join(format!(".{object}.part")),
            b"partial journal copy",
        )
        .unwrap();

        let saved = journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                2_000,
                "application/octet-stream",
                Cursor::new(b"recovered complete external source".to_vec()),
            )
            .unwrap();

        assert_eq!(journal.segment_receipt(object).unwrap().state, "finalized");
        assert_eq!(
            fs::read(&saved.path).unwrap(),
            b"recovered complete external source"
        );
        assert!(!temp.media().join(format!(".{object}.part")).exists());
    }

    #[test]
    fn restart_reconciles_rename_before_sqlite_update_and_preserves_partial_write() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        journal.db.execute(
            "INSERT INTO local_segments(object_id,session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,relative_path,state) VALUES(?1,?2,'display:1',0,1,2,'application/octet-stream',?3,'writing')",
            params![object.to_string(), session.to_string(), format!("{object}.segment")],
        ).unwrap();
        fs::write(journal.final_path(object), video_fmp4_fixture()).unwrap();
        let partial = Uuid::new_v4();
        journal.db.execute(
            "INSERT INTO local_segments(object_id,session_id,source_id,segment_index,started_at_ms,ended_at_ms,content_type,relative_path,state) VALUES(?1,?2,'display:1',1,2,3,'application/octet-stream',?3,'writing')",
            params![partial.to_string(), session.to_string(), format!("{partial}.segment")],
        ).unwrap();
        let partial_path = journal.media_root.join(format!(".{partial}.part"));
        fs::write(&partial_path, b"partial bytes").unwrap();
        drop(journal);

        let recovered = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        assert_eq!(
            recovered.segment_receipt(object).unwrap().state,
            "finalized"
        );
        assert_eq!(
            recovered.segment_receipt(partial).unwrap().state,
            "interrupted"
        );
        assert!(partial_path.exists());
        assert_eq!(recovered.pending_uploads(session).unwrap().len(), 1);
    }

    #[test]
    fn cleanup_requires_matching_upload_receipts_and_completed_manifest() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let segment = finalize(&mut journal, session, object);
        assert!(matches!(
            journal.cleanup_confirmed_segments(session),
            Err(JournalError::CleanupNotAuthorized)
        ));
        assert!(matches!(
            journal.confirmed_manifest_object_ids(session),
            Err(JournalError::CleanupNotAuthorized)
        ));
        journal.mark_upload_started(object).unwrap();
        journal.confirm_upload(&verified_receipt(&segment)).unwrap();
        journal
            .record_coverage(
                session,
                &CoverageRange {
                    source_id: "display:1".into(),
                    started_at_ms: 1_000,
                    ended_at_ms: 31_000,
                    state: proctoring_contracts::CoverageState::Captured,
                },
            )
            .unwrap();
        let proposal = journal.prepare_manifest(session, 0).unwrap();
        let manifest = manifest_receipt(&proposal, 1);
        assert!(matches!(
            journal.confirm_manifest(session, &manifest, &[]),
            Err(JournalError::ManifestMismatch)
        ));
        journal
            .confirm_manifest(session, &manifest, &[object])
            .unwrap();
        journal
            .confirm_manifest(session, &manifest, &[object])
            .unwrap();
        assert_eq!(journal.local_sessions().unwrap()[0].status, "completed");
        assert_eq!(
            journal.confirmed_manifest_object_ids(session).unwrap(),
            vec![object]
        );
        assert_eq!(journal.cleanup_confirmed_segments(session).unwrap(), 1);
        assert!(!segment.path.exists());
        assert_eq!(journal.segment_receipt(object).unwrap().state, "deleted");
        assert_eq!(journal.cleanup_confirmed_segments(session).unwrap(), 0);
    }

    #[test]
    fn manifest_proposal_is_stable_and_receipt_is_bound_to_its_digest() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let segment = finalize(&mut journal, session, object);
        journal.mark_upload_started(object).unwrap();
        journal.confirm_upload(&verified_receipt(&segment)).unwrap();
        journal
            .record_coverage(
                session,
                &CoverageRange {
                    source_id: "display:1".into(),
                    started_at_ms: 1_000,
                    ended_at_ms: 31_000,
                    state: proctoring_contracts::CoverageState::Captured,
                },
            )
            .unwrap();

        assert!(matches!(
            journal.prepare_manifest(session, 7),
            Err(JournalError::ManifestMismatch)
        ));
        let original = journal.prepare_manifest(session, 0).unwrap();
        let retry = journal.prepare_manifest(session, 99).unwrap();
        assert_eq!(original.request.manifest_id, retry.request.manifest_id);
        assert_eq!(original.request.expected_object_ids, vec![object]);
        assert_eq!(original.request.coverage, retry.request.coverage);
        assert_eq!(original.request.final_event_sequence, 0);
        assert_eq!(original.sha256, retry.sha256);
        assert!(matches!(
            journal.append_event(session, 1, "session.ended", 32_000, b"{}"),
            Err(JournalError::SessionFinalizing)
        ));
        assert!(matches!(
            journal.record_coverage(
                session,
                &CoverageRange {
                    source_id: "display:1".into(),
                    started_at_ms: 32_000,
                    ended_at_ms: 33_000,
                    state: proctoring_contracts::CoverageState::Gap,
                }
            ),
            Err(JournalError::SessionFinalizing)
        ));

        let mut bad_receipt = manifest_receipt(&original, 1);
        bad_receipt.manifest_sha256 = "0".repeat(64);
        assert!(matches!(
            journal.confirm_manifest(session, &bad_receipt, &[object]),
            Err(JournalError::ManifestMismatch)
        ));
        journal
            .confirm_manifest(session, &manifest_receipt(&original, 1), &[object])
            .unwrap();
    }

    #[test]
    fn upload_receipt_is_idempotent_and_rejects_mismatched_content() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let segment = finalize(&mut journal, session, object);
        journal.mark_upload_started(object).unwrap();
        let mut bad = verified_receipt(&segment);
        bad.sha256 = "0".repeat(64);
        assert!(matches!(
            journal.confirm_upload(&bad),
            Err(JournalError::ReceiptMismatch)
        ));
        let receipt = verified_receipt(&segment);
        journal.confirm_upload(&receipt).unwrap();
        journal.confirm_upload(&receipt).unwrap();
        assert_eq!(journal.segment_receipt(object).unwrap().state, "confirmed");
    }

    #[test]
    fn exact_coverage_retries_are_idempotent() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let range = CoverageRange {
            source_id: "display:1".into(),
            started_at_ms: 100,
            ended_at_ms: 200,
            state: proctoring_contracts::CoverageState::Gap,
        };
        journal.record_coverage(session, &range).unwrap();
        journal.record_coverage(session, &range).unwrap();
        assert_eq!(journal.coverage_ranges(session).unwrap(), vec![range]);
    }

    #[test]
    fn old_and_pending_ocr_rows_are_safe_after_repeated_recovery() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let mut j = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut j, session);
        let raw=serde_json::json!({"result":{"sourceId":"display:1","status":"complete","text":"confidential".repeat(5000),"words":[{"text":"confidential"}]}}).to_string();
        for seq in 1..=2 {
            j.append_event(session, seq, "analysis.ocr", seq, raw.as_bytes())
                .unwrap();
            assert!(
                j.event_exists_exact(session, "analysis.ocr", seq, raw.as_bytes())
                    .unwrap()
            );
        }
        assert!(
            !serde_json::to_string(&j.pending_session_events(session, 10).unwrap())
                .unwrap()
                .contains("confidential")
        );
        j.acknowledge_session_events(session, 1).unwrap();
        j.db.execute("UPDATE outbox SET payload=?1", [raw.as_bytes()])
            .unwrap();
        drop(j);
        for _ in 0..2 {
            let mut j = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
            let events = j.pending_session_events(session, 10).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].sequence, 2);
            assert_eq!(events[0].payload["wordCount"], 1);
            assert_eq!(
                j.db.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE instr(payload,'confidential')>0",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            j.append_event(session, 2, "analysis.ocr", 2, raw.as_bytes())
                .unwrap();
            assert!(
                j.append_event(session, 2, "analysis.ocr", 2, br#"{"wordCount":2}"#)
                    .is_err()
            );
        }
    }

    #[test]
    fn event_sequences_are_contiguous_idempotent_and_acknowledged_durably() {
        let temp = TempDir::new();
        let session = Uuid::new_v4();
        let mut journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        admit(&mut journal, session);
        let event = br#"{"phase":"recording"}"#;
        journal
            .append_event(session, 1, "session.started", 1_000, event)
            .unwrap();
        assert!(
            journal
                .event_exists_exact(session, "session.started", 1_000, event)
                .unwrap()
        );
        assert!(
            !journal
                .event_exists_exact(session, "session.ended", 1_000, event)
                .unwrap()
        );
        journal
            .append_event(session, 1, "session.started", 1_000, event)
            .unwrap();
        assert!(matches!(
            journal.append_event(session, 1, "session.ended", 1_000, event),
            Err(JournalError::EventConflict)
        ));
        assert!(
            journal
                .append_event(session, 3, "session.ended", 3_000, event)
                .is_err()
        );
        assert_eq!(
            journal.pending_session_events(session, 100).unwrap().len(),
            1
        );
        journal.acknowledge_session_events(session, 1).unwrap();
        assert!(
            journal
                .pending_session_events(session, 100)
                .unwrap()
                .is_empty()
        );
        let next = journal
            .append_event_next(
                session,
                "capture.source_failure",
                2_000,
                br#"{"reason":"device removed"}"#,
            )
            .unwrap();
        assert_eq!(next, 2);
        assert_eq!(
            journal.pending_session_events(session, 100).unwrap()[0].sequence,
            2
        );
    }

    #[test]
    fn opening_the_new_journal_preserves_foundation_drafts_and_events() {
        let temp = TempDir::new();
        let session_id = Uuid::new_v4();
        let event_id = Uuid::new_v4();
        let legacy = Connection::open(temp.db()).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE local_sessions(id TEXT PRIMARY KEY,status TEXT NOT NULL,created_at INTEGER NOT NULL);
                 CREATE TABLE event_outbox(id TEXT PRIMARY KEY,session_id TEXT NOT NULL REFERENCES local_sessions(id),sequence INTEGER NOT NULL,kind TEXT NOT NULL,payload TEXT NOT NULL,created_at INTEGER NOT NULL,acknowledged INTEGER NOT NULL DEFAULT 0,UNIQUE(session_id,sequence));",
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO local_sessions(id,status,created_at) VALUES(?1,'draft',1234)",
                [session_id.to_string()],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO event_outbox(id,session_id,sequence,kind,payload,created_at) VALUES(?1,?2,1,'session.draft_created','{}',1234)",
                params![event_id.to_string(), session_id.to_string()],
            )
            .unwrap();
        drop(legacy);

        let journal = Journal::open_with_media_root(temp.db(), temp.media()).unwrap();
        let sessions = journal.local_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].created_at, 1234);
        let events = journal.pending_events(10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, event_id.to_string());
        assert_eq!(events[0].payload, serde_json::json!({}));
    }
}
