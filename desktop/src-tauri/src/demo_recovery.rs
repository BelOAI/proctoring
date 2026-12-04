//! Standalone phases run by the installed demo qualification, with one process per phase.

use proctoring_client_core::{
    upload::{complete_session, upload_next_ready, UploadConfig},
    Journal,
};
use proctoring_contracts::{CoverageRange, CoverageState};
use serde_json::json;
use std::{
    error::Error,
    fs,
    path::Path,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const SOURCE: &str = "camera:0";
const VIDEO: &[u8] = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");

pub fn run(phase: &str, profile: &Path) -> Result<(), Box<dyn Error>> {
    let session: Uuid = std::env::var("PROCTORING_VIRTUAL_SESSION_ID")?.parse()?;
    let credential = std::env::var("PROCTORING_VIRTUAL_SESSION_CREDENTIAL")?;
    let mut config = UploadConfig::new("http://localhost:8080/v1");
    config.request_timeout = Duration::from_secs(5);
    config.operation_timeout = Duration::from_secs(15);
    config.max_attempts = 1;

    let database = profile.join("journal.sqlite");
    if phase == "interrupt" {
        fs::create_dir(profile)?;
    } else if phase != "resume" || !database.is_file() {
        return Err("expected interrupt or resume with an existing demo profile".into());
    }
    let journal = Mutex::new(Journal::open_with_media_root(
        database,
        profile.join("media"),
    )?);
    let evidence = match phase {
        "interrupt" => {
            journal
                .lock()
                .unwrap()
                .admit(session, i64::MAX - 1, i64::MAX)?;
            let first = stage_segment(&journal, session, 0)?;
            let sent = upload_next_ready(&journal, session, &credential, &config)?
                .ok_or("first synthetic segment was never attempted")?;
            if sent.confirmed != [first] || !sent.failed.is_empty() {
                return Err("first synthetic segment did not receive a storage receipt".into());
            }
            let second = stage_segment(&journal, session, 1)?;
            let interrupted = upload_next_ready(&journal, session, &credential, &config)?
                .ok_or("second synthetic segment was never attempted")?;
            if interrupted.retryable_failed != [second] || !interrupted.confirmed.is_empty() {
                return Err(
                    "storage disconnection did not leave the second segment retryable".into(),
                );
            }
            json!({"confirmed": first, "interrupted": second})
        }
        "resume" => {
            let (confirmed, pending) = {
                let local = journal.lock().unwrap();
                let segments = local.session_segments(session)?;
                let [first, second] = segments.as_slice() else {
                    return Err("reopened profile should contain exactly two segments".into());
                };
                let confirmed = local.segment_receipt(first.registration.object_id)?;
                let pending = local.segment_receipt(second.registration.object_id)?;
                if confirmed.receipt_json.is_none()
                    || pending.receipt_json.is_some()
                    || pending.upload_attempts != 1
                    || pending.last_error.is_none()
                {
                    return Err(
                        "reopened profile lost the first receipt or the pending retry".into(),
                    );
                }
                (confirmed, pending)
            };
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(retry) = upload_next_ready(&journal, session, &credential, &config)? {
                    if retry.confirmed != [pending.object_id] || !retry.failed.is_empty() {
                        return Err(
                            "the resumed upload did not confirm the interrupted segment".into()
                        );
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("interrupted segment did not become eligible for retry".into());
                }
                thread::sleep(Duration::from_millis(200));
            }
            let receipt = complete_session(&journal, session, &credential, &config)?;
            let local = journal.lock().unwrap();
            let resumed = local.segment_receipt(pending.object_id)?;
            if receipt.object_count != 2
                || resumed.upload_attempts != 2
                || local.segment_receipt(confirmed.object_id)? != confirmed
            {
                return Err(
                    "final manifest or preserved receipt did not reconcile after restart".into(),
                );
            }
            json!({
                "manifest_sha256": receipt.manifest_sha256,
                "segments": local.session_segments(session)?.iter().map(|segment| json!({
                    "object_id": segment.registration.object_id,
                    "sha256": segment.registration.sha256,
                    "size_bytes": segment.registration.size_bytes,
                })).collect::<Vec<_>>(),
            })
        }
        _ => unreachable!(),
    };
    println!(
        "{}",
        json!({"session_id": session, "pid": std::process::id(), "evidence": evidence})
    );
    Ok(())
}

fn stage_segment(
    journal: &Mutex<Journal>,
    session: Uuid,
    index: u32,
) -> Result<Uuid, Box<dyn Error>> {
    let object_id = Uuid::new_v4();
    let start = (1 + i64::from(index)) * 1_000;
    let end = start + 1_000;
    let mut local = journal.lock().unwrap();
    local.finalize_segment(
        session,
        object_id,
        SOURCE,
        u64::from(index),
        start,
        end,
        "video/mp4",
        VIDEO,
    )?;
    local.record_coverage(
        session,
        &CoverageRange {
            source_id: SOURCE.into(),
            started_at_ms: start,
            ended_at_ms: end,
            state: CoverageState::Captured,
        },
    )?;
    Ok(object_id)
}
