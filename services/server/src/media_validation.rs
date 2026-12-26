//! Bounded validation of stored MP4 evidence.
//!
//! Storage confirmation is not media validation. This worker claims verified
//! objects from PostgreSQL, downloads them to a private scratch file, and asks a
//! pinned/configured ffprobe executable to inspect the local file. Missing
//! tools and provider errors remain explicit `unavailable` outcomes.

use crate::{ObjectStorage, configured_bounded_usize};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    env,
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_MEDIA_BYTES: i64 = 5 * 1024 * 1024 * 1024;
const MAX_FFPROBE_OUTPUT: usize = 64 * 1024;
const MAX_ATTEMPTS: i32 = 8;
const PROCESS_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct ValidationState {
    db: PgPool,
    storage: Arc<ObjectStorage>,
    storage_slots: Arc<Semaphore>,
    ffprobe: String,
    ffprobe_available: bool,
    scratch: PathBuf,
}

#[derive(Debug)]
struct Claim {
    session_id: Uuid,
    object_id: Uuid,
    object_key: String,
    content_type: String,
    size_bytes: i64,
    attempt: i32,
    media_profile: Option<String>,
}

#[derive(Debug)]
enum Outcome {
    Valid(Option<i64>),
    Invalid(String),
    Unavailable(String),
    Retry(String),
}

#[derive(Deserialize)]
struct ProbeOutput {
    format: ProbeFormat,
    streams: Vec<ProbeStream>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    format_name: String,
}

#[derive(Deserialize)]
struct ProbeStream {
    codec_type: String,
}

pub fn spawn(db: PgPool, storage: Arc<ObjectStorage>, storage_slots: Arc<Semaphore>) {
    let worker_count = configured_bounded_usize("MEDIA_VALIDATION_WORKERS", 1, 4);
    let ffprobe = env::var("FFPROBE_PATH").unwrap_or_else(|_| "ffprobe".into());
    let ffprobe_available = probe_executable(&ffprobe);
    let scratch = env::var_os("MEDIA_VALIDATION_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("proctoring-media-validation"));
    let state = ValidationState {
        db,
        storage,
        storage_slots,
        ffprobe,
        ffprobe_available,
        scratch,
    };
    for worker in 0..worker_count {
        let state = state.clone();
        tokio::spawn(async move {
            tracing::info!(worker, "media validation worker started");
            loop {
                match run_one(&state).await {
                    Ok(true) => {}
                    Ok(false) => tokio::time::sleep(Duration::from_secs(2)).await,
                    Err(error) => {
                        tracing::warn!(worker, %error, "media validation worker iteration failed");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }
}

async fn run_one(state: &ValidationState) -> Result<bool, String> {
    let Some(claim) = claim_one(state).await? else {
        return Ok(false);
    };
    let outcome = if claim.media_profile.as_deref() == Some(proctoring_contracts::fmp4::PROFILE)
        || state.ffprobe_available
    {
        let validation = validate_one(state, &claim);
        tokio::pin!(validation);
        loop {
            tokio::select! {
                outcome = &mut validation => break outcome,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {
                    if let Err(error) = renew_lease(state, &claim).await {
                        tracing::warn!(session_id=%claim.session_id, object_id=%claim.object_id, %error, "could not renew media validation lease");
                    }
                }
            }
        }
    } else {
        Outcome::Unavailable(
            "ffprobe is not installed at FFPROBE_PATH; media remains unvalidated".into(),
        )
    };
    if let Outcome::Invalid(reason) | Outcome::Unavailable(reason) = &outcome {
        tracing::warn!(
            session_id = %claim.session_id,
            object_id = %claim.object_id,
            media_profile = ?claim.media_profile,
            content_type = %claim.content_type,
            %reason,
            "stored evidence media validation did not succeed"
        );
    }
    match &outcome {
        Outcome::Retry(reason) if claim.attempt < MAX_ATTEMPTS => {
            defer_retry(state, &claim, reason).await?;
            tracing::warn!(session_id=%claim.session_id, object_id=%claim.object_id, attempt=claim.attempt, %reason, "media validation will retry");
        }
        Outcome::Retry(reason) => {
            finish(state, &claim, "unavailable", reason, None).await?;
        }
        Outcome::Valid(init) => finish(state, &claim, "valid", "", *init).await?,
        Outcome::Invalid(reason) => finish(state, &claim, "invalid", reason, None).await?,
        Outcome::Unavailable(reason) => finish(state, &claim, "unavailable", reason, None).await?,
    }
    Ok(true)
}

async fn renew_lease(state: &ValidationState, claim: &Claim) -> Result<(), String> {
    // media_validation_attempts is the claim's fencing token. A worker that
    // lost its lease must not extend a newer worker's claim.
    sqlx::query("UPDATE evidence_objects SET media_validation_lease_until=now()+interval '2 minutes',updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='verified' AND media_validation_status='pending' AND media_validation_attempts=$3")
        .bind(claim.session_id)
        .bind(claim.object_id)
        .bind(claim.attempt)
        .execute(&state.db)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn probe_executable(path: &str) -> bool {
    let Ok(mut child) = Command::new(path)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

async fn claim_one(state: &ValidationState) -> Result<Option<Claim>, String> {
    let row = sqlx::query_as::<_, (Uuid, Uuid, String, String, i64, i32, Option<String>)>(
        "WITH candidate AS (SELECT e.session_id,e.object_id FROM evidence_objects e JOIN sessions s ON s.id=e.session_id WHERE e.state='verified' AND e.media_validation_status='pending' AND s.status IN ('recording','uploading','completed') AND s.retention_deadline>now() AND (e.media_validation_lease_until IS NULL OR e.media_validation_lease_until<=now()) ORDER BY e.verified_at,e.session_id,e.object_id LIMIT 1 FOR UPDATE OF e SKIP LOCKED) UPDATE evidence_objects e SET media_validation_lease_until=now()+interval '2 minutes',media_validation_attempts=e.media_validation_attempts+1,updated_at=now() FROM candidate c WHERE e.session_id=c.session_id AND e.object_id=c.object_id RETURNING e.session_id,e.object_id,e.object_key,e.content_type,e.size_bytes,e.media_validation_attempts,e.media_profile",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|error| error.to_string())?;
    Ok(row.map(|row| Claim {
        session_id: row.0,
        object_id: row.1,
        object_key: row.2,
        content_type: row.3,
        size_bytes: row.4,
        attempt: row.5,
        media_profile: row.6,
    }))
}

async fn validate_one(state: &ValidationState, claim: &Claim) -> Outcome {
    if claim.size_bytes <= 0 || claim.size_bytes > MAX_MEDIA_BYTES {
        return Outcome::Invalid(
            "Stored media size is outside the 1-byte to 5-GiB validation bound".into(),
        );
    }
    let temp = match create_scratch(&state.scratch) {
        Ok(path) => path,
        Err(error) => return Outcome::Unavailable(error),
    };
    let result = download_and_probe(state, claim, &temp).await;
    let _ = fs::remove_file(&temp);
    result
}

fn create_scratch(root: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(root)
        .map_err(|error| format!("could not create media validation scratch directory: {error}"))?;
    let path = root.join(format!("{}.media", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&path)
        .map_err(|error| format!("could not create private media validation file: {error}"))?;
    Ok(path)
}

async fn download_and_probe(state: &ValidationState, claim: &Claim, path: &Path) -> Outcome {
    let permit = match tokio::time::timeout(
        Duration::from_secs(2),
        state.storage_slots.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        _ => {
            return Outcome::Retry(
                "object-store validation capacity is temporarily unavailable".into(),
            );
        }
    };
    let response = state
        .storage
        .client
        .get_object()
        .bucket(&state.storage.bucket)
        .key(&claim.object_key)
        .send()
        .await;
    let mut response = match response {
        Ok(response) => response,
        Err(error) => {
            return Outcome::Retry(format!(
                "could not read verified evidence from object storage: {error}"
            ));
        }
    };
    let mut file = match tokio::fs::OpenOptions::new().write(true).open(path).await {
        Ok(file) => file,
        Err(error) => {
            return Outcome::Unavailable(format!(
                "could not open private validation file: {error}"
            ));
        }
    };
    let mut bytes_written: i64 = 0;
    while let Some(next) = response.body.next().await {
        let chunk = match next {
            Ok(chunk) => chunk,
            Err(error) => {
                return Outcome::Retry(format!("object-store media download failed: {error}"));
            }
        };
        bytes_written = match bytes_written.checked_add(chunk.len() as i64) {
            Some(size) if size <= claim.size_bytes && size <= MAX_MEDIA_BYTES => size,
            _ => {
                return Outcome::Invalid(
                    "Stored media exceeded its registered size during validation".into(),
                );
            }
        };
        if let Err(error) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
            return Outcome::Unavailable(format!(
                "could not write validation scratch file: {error}"
            ));
        }
    }
    if let Err(error) = tokio::io::AsyncWriteExt::flush(&mut file).await {
        return Outcome::Unavailable(format!("could not flush private validation file: {error}"));
    }
    drop(file);
    drop(permit);
    if bytes_written != claim.size_bytes {
        return Outcome::Invalid(
            "Stored media length differs from the verified object size".into(),
        );
    }
    match tokio::task::spawn_blocking({
        let ffprobe = state.ffprobe.clone();
        let path = path.to_owned();
        let content_type = claim.content_type.clone();
        let media_profile = claim.media_profile.clone();
        move || {
            use proctoring_contracts::fmp4::{self, TrackKind};
            if media_profile.as_deref() == Some(fmp4::PROFILE) {
                let kind = match content_type.as_str() {
                    "video/mp4" => TrackKind::Video,
                    "audio/mp4" => TrackKind::Audio,
                    _ => return Outcome::Invalid("Unexpected fMP4 media type".into()),
                };
                let mut bytes = Vec::new();
                use std::io::Read;
                let result = fs::File::open(&path).and_then(|file| {
                    file.take(fmp4::MAX_OBJECT_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)
                });
                if let Err(error) = result {
                    return Outcome::Unavailable(format!("could not read fMP4 object: {error}"));
                }
                return match fmp4::inspect(&bytes, kind) {
                    Ok(report)
                        if report.duration.exceeds_milliseconds_with_aac_codec_padding(
                            fmp4::MAX_OBJECT_DURATION_MS as u64,
                        ) =>
                    {
                        Outcome::Invalid(
                            "fMP4 media track exceeds the 30-second profile limit plus AAC-LC priming and final-frame padding".into(),
                        )
                    }
                    Ok(report) => Outcome::Valid(Some(report.initialization_bytes as i64)),
                    Err(error) => Outcome::Invalid(error.into()),
                };
            }
            run_ffprobe(&ffprobe, &path, &content_type)
        }
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Outcome::Unavailable(format!("media validation process failed: {error}")),
    }
}

fn run_ffprobe(ffprobe: &str, path: &Path, content_type: &str) -> Outcome {
    let mut child = match Command::new(ffprobe)
        .args([
            "-v",
            "quiet",
            "-max_alloc",
            "16777216",
            "-probesize",
            "4194304",
            "-analyzeduration",
            "5000000",
            "-max_streams",
            "32",
            "-show_entries",
            "format=format_name:stream=codec_type",
            "-of",
            "json",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Outcome::Unavailable(
                "ffprobe is not installed at FFPROBE_PATH; media remains unvalidated".into(),
            );
        }
        Err(error) => return Outcome::Unavailable(format!("could not start ffprobe: {error}")),
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Outcome::Unavailable("ffprobe stdout pipe was unavailable".into());
    };
    // Drain stdout fully to avoid blocking the child, but retain at most 64 KiB.
    let reader = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buffer = [0u8; 4096];
        let mut total = 0usize;
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let remaining = MAX_FFPROBE_OUTPUT.saturating_sub(kept.len());
                    kept.extend_from_slice(&buffer[..read.min(remaining)]);
                    total = total.saturating_add(read);
                }
            }
        }
        (kept, total)
    });
    let deadline = Instant::now() + PROCESS_DEADLINE;
    let mut wait_failed = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                wait_failed = true;
                break None;
            }
        }
    };
    let (output, total) = reader.join().unwrap_or_default();
    if wait_failed {
        return Outcome::Unavailable("could not observe ffprobe process completion".into());
    }
    if status.is_none() {
        return Outcome::Unavailable("ffprobe exceeded its 15-second per-object deadline".into());
    }
    if total > MAX_FFPROBE_OUTPUT {
        return Outcome::Unavailable(
            "ffprobe metadata exceeded its 64-KiB validation output bound".into(),
        );
    }
    if !status.is_some_and(|status| status.success()) {
        return Outcome::Invalid("ffprobe could not parse the stored media container".into());
    }
    let parsed: ProbeOutput = match serde_json::from_slice(&output) {
        Ok(parsed) => parsed,
        Err(_) => return Outcome::Invalid("ffprobe returned malformed media metadata".into()),
    };
    let format = parsed.format.format_name.to_ascii_lowercase();
    if !format.split(',').any(|name| name == "mp4" || name == "mov") {
        return Outcome::Invalid("stored evidence is not an MP4-compatible media container".into());
    }
    let has_video = parsed
        .streams
        .iter()
        .any(|stream| stream.codec_type == "video");
    let has_audio = parsed
        .streams
        .iter()
        .any(|stream| stream.codec_type == "audio");
    match content_type {
        "video/mp4" if has_video => Outcome::Valid(None),
        "audio/mp4" if has_audio => Outcome::Valid(None),
        "video/mp4" => Outcome::Invalid("video/mp4 evidence has no video stream".into()),
        "audio/mp4" => Outcome::Invalid("audio/mp4 evidence has no audio stream".into()),
        _ => Outcome::Invalid("content type is not a supported MP4 evidence type".into()),
    }
}

async fn defer_retry(state: &ValidationState, claim: &Claim, reason: &str) -> Result<(), String> {
    let delay = 2u64.saturating_pow(claim.attempt.min(8) as u32).min(300);
    sqlx::query("UPDATE evidence_objects SET media_validation_lease_until=now()+make_interval(secs=>$3),media_validation_error=$4,updated_at=now() WHERE session_id=$1 AND object_id=$2 AND media_validation_status='pending' AND media_validation_attempts=$5")
        .bind(claim.session_id).bind(claim.object_id).bind(delay as f64).bind(truncate_error(reason)).bind(claim.attempt)
        .execute(&state.db).await.map_err(|error| error.to_string())?;
    Ok(())
}

async fn finish(
    state: &ValidationState,
    claim: &Claim,
    status: &str,
    reason: &str,
    init: Option<i64>,
) -> Result<(), String> {
    let mut tx = state.db.begin().await.map_err(|error| error.to_string())?;
    // Take the session lock before the object, just like manifest completion.
    sqlx::query("SELECT id FROM sessions WHERE id=$1 FOR UPDATE")
        .bind(claim.session_id)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    let updated = sqlx::query("UPDATE evidence_objects SET initialization_bytes=$6,media_validation_status=$3,media_validation_error=NULLIF($4,''),media_validation_lease_until=NULL,updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='verified' AND media_validation_status='pending' AND media_validation_attempts=$5")
        .bind(claim.session_id).bind(claim.object_id).bind(status).bind(truncate_error(reason)).bind(claim.attempt).bind(init)
        .execute(&mut *tx).await.map_err(|error| error.to_string())?.rows_affected();
    if updated == 0 {
        tx.rollback().await.map_err(|error| error.to_string())?;
        return Ok(());
    }
    let object_revision: i64 = sqlx::query_scalar(
        "UPDATE sessions SET revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision",
    )
    .bind(claim.session_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| error.to_string())?;
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'evidence.media_validated',jsonb_build_object('session_id',$1::text,'object_id',$3::text,'media_validation_status',$4::text,'reason',NULLIF($5,'')))")
        .bind(claim.session_id).bind(object_revision).bind(claim.object_id).bind(status).bind(truncate_error(reason))
        .execute(&mut *tx).await.map_err(|error| error.to_string())?;

    update_status(&mut tx, claim.session_id).await?;
    tx.commit().await.map_err(|error| error.to_string())?;
    Ok(())
}

fn truncate_error(value: &str) -> String {
    value.chars().take(512).collect()
}

// Also called when the last object was validated before manifest submission.
// A single invalid object cannot release the job while others remain pending.
pub async fn update_status(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
) -> Result<(), String> {
    let session = sqlx::query_as::<_, (String, String)>(
        "SELECT storage_status,media_validation_status FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    if session.0 == "complete" {
        let counts = sqlx::query_as::<_, (i64, i64, i64)>("SELECT count(*),count(*) FILTER (WHERE media_validation_status='valid'),count(*) FILTER (WHERE media_validation_status IN ('invalid','unavailable')) FROM evidence_objects WHERE session_id=$1 AND state='verified'")
            .bind(session_id).fetch_one(&mut **tx).await.map_err(|error| error.to_string())?;
        let desired = if counts.0 > counts.1 + counts.2 {
            "pending"
        } else if counts.2 > 0 {
            "failed"
        } else if counts.0 == counts.1 {
            "complete"
        } else {
            "pending"
        };
        if desired != session.1 {
            let revision: i64 = sqlx::query_scalar("UPDATE sessions SET media_validation_status=$2,revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision")
                .bind(session_id).bind(desired).fetch_one(&mut **tx).await.map_err(|error| error.to_string())?;
            sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'session.media_validation_updated',jsonb_build_object('session_id',$1::text,'media_validation_status',$3::text,'valid_objects',$4::bigint,'invalid_or_unavailable_objects',$5::bigint,'total_objects',$6::bigint))")
                .bind(session_id).bind(revision).bind(desired).bind(counts.1).bind(counts.2).bind(counts.0)
                .execute(&mut **tx).await.map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}
