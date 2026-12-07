//! Durable evidence finalization boundary for the Windows capture adapter.
//!
//! The Windows Media Foundation encoder must first finish a source-specific
//! MP4 file. This sink validates the container marker, then hands the file to
//! the durable client journal. It deliberately does not treat raw capture
//! packets or an encoder's in-progress file as evidence.

use proctoring_client_core::{Journal, JournalError};
use proctoring_contracts::{CoverageRange, CoverageState};
use serde::Serialize;
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// Session-bound information provided after the host has admitted an
/// entitlement. Deadlines are absolute Unix milliseconds; the client may not
/// extend them. This type is an internal adapter input, not a Tauri command
/// payload.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdmittedRecordingWindow {
    pub session_id: Uuid,
    pub started_at_unix_ms: i64,
    pub recording_deadline_unix_ms: i64,
    pub upload_deadline_unix_ms: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowsSegmentReceipt {
    pub object_id: String,
    pub source_id: String,
    pub segment_index: u64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub size_bytes: u64,
    pub sha256: String,
    pub content_md5: String,
    pub storage_state: &'static str,
    pub media_validation_state: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SinkError {
    #[error("recording deadline has expired or segment ends beyond its admission")]
    RecordingDeadline,
    #[error("segment timestamps must be positive, ordered, and at most 30 seconds")]
    InvalidTimeline,
    #[error("segment must be a finalized MP4 file beginning with an ftyp box")]
    InvalidMp4,
    #[error("Windows evidence journal is unavailable")]
    JournalLock,
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("system clock is before Unix epoch")]
    Clock,
}

/// Finalize a completed source-specific MP4 segment into the desktop journal.
/// The encoder writes to a staging file and calls this only after its MP4
/// `finish` operation succeeds. Failed finalization leaves the staging file in
/// place for diagnosis/recovery; it is never silently deleted.
pub(crate) fn finalize_mp4_segment(
    journal: &Arc<Mutex<Journal>>,
    admitted: AdmittedRecordingWindow,
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    staging_path: &Path,
) -> Result<WindowsSegmentReceipt, SinkError> {
    finalize_media_segment(
        journal,
        admitted,
        source_id,
        segment_index,
        started_at_ms,
        ended_at_ms,
        "video/mp4",
        staging_path,
    )
}

pub(crate) fn finalize_media_segment(
    journal: &Arc<Mutex<Journal>>,
    admitted: AdmittedRecordingWindow,
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: &str,
    staging_path: &Path,
) -> Result<WindowsSegmentReceipt, SinkError> {
    finalize_media_segment_inner(
        journal,
        admitted,
        Uuid::new_v4(),
        source_id,
        segment_index,
        started_at_ms,
        ended_at_ms,
        content_type,
        staging_path,
        true,
    )
}

/// Import a staged MP4 with its sidecar-bound object ID. This path preserves
/// the source file so recovery can verify it again after a crash.
pub(crate) fn finalize_media_segment_with_object(
    journal: &Arc<Mutex<Journal>>,
    admitted: AdmittedRecordingWindow,
    object_id: Uuid,
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: &str,
    staging_path: &Path,
) -> Result<WindowsSegmentReceipt, SinkError> {
    finalize_media_segment_inner(
        journal,
        admitted,
        object_id,
        source_id,
        segment_index,
        started_at_ms,
        ended_at_ms,
        content_type,
        staging_path,
        false,
    )
}

fn finalize_media_segment_inner(
    journal: &Arc<Mutex<Journal>>,
    admitted: AdmittedRecordingWindow,
    object_id: Uuid,
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: &str,
    staging_path: &Path,
    remove_staging: bool,
) -> Result<WindowsSegmentReceipt, SinkError> {
    validate_segment_window(admitted, started_at_ms, ended_at_ms)?;
    validate_mp4_file(staging_path)?;
    if !matches!(content_type, "video/mp4" | "audio/mp4") {
        return Err(SinkError::InvalidMp4);
    }

    let file = File::open(staging_path)?;
    let finalized = journal
        .lock()
        .map_err(|_| SinkError::JournalLock)?
        .finalize_segment(
            admitted.session_id,
            object_id,
            source_id,
            segment_index,
            started_at_ms,
            ended_at_ms,
            content_type,
            file,
        )?;

    let captured = CoverageRange {
        source_id: source_id.to_owned(),
        started_at_ms,
        ended_at_ms,
        state: CoverageState::Captured,
    };
    let event = serde_json::to_vec(&serde_json::json!({
        "objectId": object_id,
        "sourceId": source_id,
        "segmentIndex": segment_index,
        "startedAtMs": started_at_ms,
        "endedAtMs": ended_at_ms,
        "sha256": finalized.registration.sha256,
        "storageState": "local_finalized",
        "mediaValidationState": "pending"
    }))
    .map_err(JournalError::from)?;
    let mut journal = journal.lock().map_err(|_| SinkError::JournalLock)?;
    journal.record_coverage(admitted.session_id, &captured)?;
    if !journal.event_exists_exact(
        admitted.session_id,
        "evidence.segment_finalized",
        ended_at_ms,
        &event,
    )? {
        journal.append_event_next(
            admitted.session_id,
            "evidence.segment_finalized",
            ended_at_ms,
            &event,
        )?;
    }
    // The journal now owns an atomically copied, checksum-verified local file.
    // Cleanup is best effort so a filesystem cleanup error cannot make a
    // durable finalized segment look uncommitted and trigger duplicate import.
    if remove_staging {
        let _ = std::fs::remove_file(staging_path);
    }

    Ok(WindowsSegmentReceipt {
        object_id: finalized.registration.object_id.to_string(),
        source_id: finalized.registration.source_id,
        segment_index: finalized.registration.segment_index,
        started_at_ms: finalized.registration.started_at_ms,
        ended_at_ms: finalized.registration.ended_at_ms,
        size_bytes: finalized.registration.size_bytes,
        sha256: finalized.registration.sha256,
        content_md5: finalized.registration.content_md5,
        storage_state: "local_finalized",
        media_validation_state: "pending",
    })
}

/// Persist a technical gap or unavailable source interval without converting
/// it into captured coverage. This is used for queue overflow, permissions,
/// device loss, and encoder failures.
pub(crate) fn record_source_state(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    source_id: &str,
    started_at_ms: i64,
    ended_at_ms: i64,
    state: CoverageState,
    reason: &str,
) -> Result<(), SinkError> {
    if source_id.is_empty()
        || source_id.len() > 128
        || started_at_ms <= 0
        || ended_at_ms <= started_at_ms
        || reason.len() > 2048
        || state == CoverageState::Captured
        || state == CoverageState::Pending
    {
        return Err(SinkError::InvalidTimeline);
    }
    let coverage_state = match &state {
        CoverageState::Gap => "gap",
        CoverageState::Unavailable => "unavailable",
        CoverageState::Captured => unreachable!(),
        CoverageState::Pending => unreachable!(),
    };
    let mut journal = journal.lock().map_err(|_| SinkError::JournalLock)?;
    journal.record_coverage(
        session_id,
        &CoverageRange {
            source_id: source_id.to_owned(),
            started_at_ms,
            ended_at_ms,
            state,
        },
    )?;
    let event = serde_json::to_vec(&serde_json::json!({
        "sourceId": source_id,
        "startedAtMs": started_at_ms,
        "endedAtMs": ended_at_ms,
        "coverageState": coverage_state,
        "reason": reason
    }))
    .map_err(JournalError::from)?;
    journal.append_event_next(session_id, "capture.source_state", ended_at_ms, &event)?;
    Ok(())
}

fn validate_segment_window(
    admitted: AdmittedRecordingWindow,
    started_at_ms: i64,
    ended_at_ms: i64,
) -> Result<(), SinkError> {
    if started_at_ms <= 0
        || ended_at_ms <= started_at_ms
        || ended_at_ms.saturating_sub(started_at_ms) > 30_000
        || admitted.started_at_unix_ms <= 0
        || admitted.recording_deadline_unix_ms <= admitted.started_at_unix_ms
        || admitted.upload_deadline_unix_ms < admitted.recording_deadline_unix_ms
    {
        return Err(SinkError::InvalidTimeline);
    }
    let segment_end_unix_ms = admitted
        .started_at_unix_ms
        .checked_add(ended_at_ms)
        .ok_or(SinkError::InvalidTimeline)?;
    let now = unix_time_ms()?;
    if segment_end_unix_ms > admitted.recording_deadline_unix_ms
        || now > admitted.upload_deadline_unix_ms
    {
        return Err(SinkError::RecordingDeadline);
    }
    Ok(())
}

/// A cheap structural guard only. Server-side media validation remains
/// pending; this does not claim that the codec is playable on every client.
fn validate_mp4_file(path: &Path) -> Result<(), SinkError> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if !(16..=5 * 1024 * 1024 * 1024).contains(&len) {
        return Err(SinkError::InvalidMp4);
    }
    let mut header = [0_u8; 12];
    file.read_exact(&mut header)?;
    let box_size = u32::from_be_bytes(header[0..4].try_into().expect("fixed-width slice")) as u64;
    if &header[4..8] != b"ftyp" || box_size < 16 || box_size > len {
        return Err(SinkError::InvalidMp4);
    }
    Ok(())
}

fn unix_time_ms() -> Result<i64, SinkError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .map_err(|_| SinkError::Clock)
}
