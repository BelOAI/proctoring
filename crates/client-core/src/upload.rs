//! Bounded direct and resumable multipart HTTP uploads for finalized segments.
//!
//! The journal remains the authority for local durability. This coordinator
//! marks attempts before network work, records each terminal failure, and only
//! marks a segment confirmed after the server returns a checksum receipt.

use crate::{FinalizedSegment, Journal, JournalError, ManifestProposal};
use base64::{Engine, engine::general_purpose::STANDARD};
use md5::Md5;
use proctoring_contracts::{
    EventAck, EventBatch, EvidenceCompletionRequest, EvidenceReceipt, EvidenceState,
    EvidenceUpload, SessionManifestReceipt,
};
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest;
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

const PART_BYTES: u64 = 8 * 1024 * 1024;
const DIRECT_LIMIT_BYTES: u64 = PART_BYTES;

#[derive(Clone, Debug)]
pub struct UploadConfig {
    /// API root, for example `https://proctoring.example/v1`.
    pub api_base: String,
    /// Per-request timeout; each request is also capped by the operation deadline.
    pub request_timeout: Duration,
    /// Whole-object deadline, including retry backoff.
    pub operation_timeout: Duration,
    pub max_attempts: u32,
    /// Number of distinct finalized segments uploaded simultaneously; capped at two.
    pub max_concurrent: usize,
}

impl UploadConfig {
    pub fn new(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            request_timeout: Duration::from_secs(30),
            operation_timeout: Duration::from_secs(15 * 60),
            max_attempts: 6,
            max_concurrent: 2,
        }
    }
}

#[derive(Debug, Error)]
pub enum UploadError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("server returned HTTP {status}: {message}")]
    Status { status: u16, message: String },
    #[error("invalid upload protocol response: {0}")]
    Protocol(String),
    #[error("upload operation deadline elapsed")]
    Deadline,
    #[error("session cannot be completed while evidence segments remain unconfirmed")]
    PendingEvidence,
    #[error("upload worker panicked")]
    WorkerPanic,
    #[error("local journal lock is unavailable")]
    JournalLock,
}

impl UploadError {
    fn retryable(&self) -> bool {
        match self {
            Self::Http(_) | Self::Deadline => true,
            Self::Status { status, .. } => *status == 408 || *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
pub struct UploadReport {
    pub confirmed: Vec<Uuid>,
    pub failed: Vec<(Uuid, String)>,
    pub acknowledged_events: Option<i64>,
}

/// Upload one ordered batch of durable session events and mark it acknowledged
/// only after the server confirms the final sequence. Exact retries are safe
/// because the server compares event sequence, content, and timestamp.
pub fn sync_pending_events(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<Option<i64>, UploadError> {
    validate_api_base(&config.api_base)?;
    let events = lock_journal(journal)?.pending_session_events(session_id, 100)?;
    if events.is_empty() {
        return Ok(None);
    }
    if events
        .windows(2)
        .any(|pair| pair[1].sequence != pair[0].sequence + 1)
    {
        return Err(UploadError::Protocol(
            "pending session events are not a contiguous sequence".into(),
        ));
    }
    let expected_ack = events.last().expect("nonempty event batch").sequence;
    let batch = EventBatch { events };
    let deadline = Instant::now() + config.operation_timeout;
    let client = Client::builder()
        .connect_timeout(config.request_timeout.min(config.operation_timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = format!(
        "{}/sessions/{session_id}/events",
        api_root(&config.api_base)
    );
    let attempts = config.max_attempts.max(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        if Instant::now() >= deadline {
            return Err(last_error.unwrap_or(UploadError::Deadline));
        }
        match post_json::<_, EventAck>(
            &client,
            &url,
            credential,
            &batch,
            deadline,
            config.request_timeout,
        ) {
            Ok(ack) if ack.acknowledged_sequence == expected_ack => {
                lock_journal(journal)?.acknowledge_session_events(session_id, expected_ack)?;
                return Ok(Some(expected_ack));
            }
            Ok(_) => {
                return Err(UploadError::Protocol(
                    "server acknowledged a different event sequence".into(),
                ));
            }
            Err(error) if error.retryable() && attempt + 1 < attempts => {
                let delay = retry_delay(attempt, session_id);
                if Instant::now() + delay >= deadline {
                    return Err(error);
                }
                thread::sleep(delay);
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or(UploadError::Deadline))
}

/// Uploads all currently finalized segments for a session. Work is dispatched
/// in batches of at most two; SQLite is only touched by this caller thread, so
/// network workers cannot block or re-enter SQLite callbacks.
pub fn upload_pending(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<UploadReport, UploadError> {
    upload_pending_limited(journal, session_id, credential, config, usize::MAX, None)
}

/// Upload at most one configured concurrency batch for background polling.
/// A later poll resumes from the durable pending queue, which prevents a large
/// backlog from making one background pass drain every segment before it can
/// revisit the session.
pub fn upload_pending_batch(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<UploadReport, UploadError> {
    upload_pending_limited(
        journal,
        session_id,
        credential,
        config,
        config.max_concurrent.clamp(1, 2),
        Some(1),
    )
}

fn upload_pending_limited(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
    max_segments: usize,
    max_event_batches: Option<usize>,
) -> Result<UploadReport, UploadError> {
    validate_api_base(&config.api_base)?;
    let acknowledged_events =
        sync_event_batches(journal, session_id, credential, config, max_event_batches)?;
    let segments = lock_journal(journal)?.pending_uploads(session_id)?;
    let width = config.max_concurrent.clamp(1, 2);
    let mut report = UploadReport::default();

    for batch in bounded_upload_batch(&segments, max_segments).chunks(width) {
        let mut jobs = Vec::with_capacity(batch.len());
        for segment in batch {
            lock_journal(journal)?.mark_upload_started(segment.registration.object_id)?;
            jobs.push((segment.clone(), credential.to_owned()));
        }
        let outcomes = thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(segment, credential)| {
                    let config = config.clone();
                    scope.spawn(move || {
                        let id = segment.registration.object_id;
                        (id, upload_with_retries(&segment, &credential, &config))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().map_err(|_| UploadError::WorkerPanic))
                .collect::<Result<Vec<_>, _>>()
        })?;

        for (object_id, outcome) in outcomes {
            match outcome {
                Ok(receipt) => {
                    lock_journal(journal)?.confirm_upload(&receipt)?;
                    report.confirmed.push(object_id);
                }
                Err(error) => {
                    let message = error.to_string();
                    lock_journal(journal)?.record_upload_failure(object_id, &message)?;
                    report.failed.push((object_id, message));
                }
            }
        }
    }
    report.acknowledged_events = acknowledged_events;
    Ok(report)
}

fn bounded_upload_batch<T>(segments: &[T], maximum: usize) -> &[T] {
    &segments[..segments.len().min(maximum)]
}

/// Explicitly close a session after all current evidence and lifecycle events
/// have been acknowledged. Continuous calls to `upload_pending` never seal a
/// manifest or stop future recording segments.
pub fn complete_session(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<SessionManifestReceipt, UploadError> {
    let report = upload_pending(journal, session_id, credential, config)?;
    if !report.failed.is_empty()
        || !lock_journal(journal)?
            .pending_uploads(session_id)?
            .is_empty()
    {
        return Err(UploadError::PendingEvidence);
    }
    sync_all_pending_events(journal, session_id, credential, config)?;
    let proposal = {
        let mut journal = lock_journal(journal)?;
        let final_event_sequence = journal.final_event_sequence(session_id)?;
        journal.prepare_manifest(session_id, final_event_sequence)?
    };
    let receipt = complete_manifest_with_retries(&proposal, session_id, credential, config)?;
    lock_journal(journal)?.confirm_manifest(
        session_id,
        &receipt,
        &proposal.request.expected_object_ids,
    )?;
    Ok(receipt)
}

fn sync_all_pending_events(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<Option<i64>, UploadError> {
    sync_event_batches(journal, session_id, credential, config, None)
}

fn sync_event_batches(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
    max_batches: Option<usize>,
) -> Result<Option<i64>, UploadError> {
    let mut last_acknowledged = None;
    let mut batches = 0;
    loop {
        if max_batches.is_some_and(|maximum| batches >= maximum) {
            break;
        }
        let Some(sequence) = sync_pending_events(journal, session_id, credential, config)? else {
            break;
        };
        last_acknowledged = Some(sequence);
        batches += 1;
    }
    Ok(last_acknowledged)
}

fn lock_journal(
    journal: &Mutex<Journal>,
) -> Result<std::sync::MutexGuard<'_, Journal>, UploadError> {
    journal.lock().map_err(|_| UploadError::JournalLock)
}

fn complete_manifest_with_retries(
    proposal: &ManifestProposal,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<SessionManifestReceipt, UploadError> {
    validate_api_base(&config.api_base)?;
    let deadline = Instant::now() + config.operation_timeout;
    let client = Client::builder()
        .connect_timeout(config.request_timeout.min(config.operation_timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = format!(
        "{}/sessions/{session_id}/manifest/complete",
        api_root(&config.api_base)
    );
    let attempts = config.max_attempts.max(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        if Instant::now() >= deadline {
            return Err(last_error.unwrap_or(UploadError::Deadline));
        }
        match post_json(
            &client,
            &url,
            credential,
            &proposal.request,
            deadline,
            config.request_timeout,
        ) {
            Ok(receipt) => return Ok(receipt),
            Err(error) if error.retryable() && attempt + 1 < attempts => {
                let delay = retry_delay(attempt, session_id);
                if Instant::now() + delay >= deadline {
                    return Err(error);
                }
                thread::sleep(delay);
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or(UploadError::Deadline))
}

fn upload_with_retries(
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
) -> Result<EvidenceReceipt, UploadError> {
    let deadline = Instant::now() + config.operation_timeout;
    let client = Client::builder()
        .connect_timeout(config.request_timeout.min(config.operation_timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let attempts = config.max_attempts.max(1);
    let mut last_error = None;

    for attempt in 0..attempts {
        if Instant::now() >= deadline {
            return Err(last_error.unwrap_or(UploadError::Deadline));
        }
        match upload_once(&client, segment, credential, config, deadline) {
            Ok(receipt) => return Ok(receipt),
            Err(error) if error.retryable() && attempt + 1 < attempts => {
                let delay = retry_delay(attempt, segment.registration.object_id);
                if Instant::now() + delay >= deadline {
                    return Err(error);
                }
                thread::sleep(delay);
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or(UploadError::Deadline))
}

fn upload_once(
    client: &Client,
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
    deadline: Instant,
) -> Result<EvidenceReceipt, UploadError> {
    let session = segment.session_id;
    let object = segment.registration.object_id;
    let registered: EvidenceUpload = post_json(
        client,
        &format!("{}/sessions/{session}/evidence", api_root(&config.api_base)),
        credential,
        &segment.registration,
        deadline,
        config.request_timeout,
    )?;
    if registered.object_id != object {
        return Err(UploadError::Protocol(
            "registration returned a different object id".into(),
        ));
    }

    let receipt = if matches!(&registered.state, EvidenceState::Verified) {
        // Registration is idempotent and can report a server-verified object
        // after a lost completion response. The completion endpoint returns
        // its durable receipt without another object-store operation.
        post_json(
            client,
            &format!(
                "{}/sessions/{session}/evidence/{object}/complete",
                api_root(&config.api_base)
            ),
            credential,
            &EvidenceCompletionRequest {
                sha256: segment.registration.sha256.clone(),
            },
            deadline,
            config.request_timeout,
        )?
    } else if segment.registration.size_bytes <= DIRECT_LIMIT_BYTES {
        if matches!(&registered.state, EvidenceState::Uploading) {
            let url = registered.upload_url.as_deref().ok_or_else(|| {
                UploadError::Protocol("uploading registration omitted upload_url".into())
            })?;
            let mut request = client.put(url);
            for (name, value) in &registered.required_headers {
                request = request.header(name, value);
            }
            request = request
                .header(
                    reqwest::header::CONTENT_LENGTH,
                    segment.registration.size_bytes,
                )
                .timeout(remaining(deadline, config.request_timeout)?)
                .body(Body::new(File::open(&segment.path)?));
            ensure_success(request.send()?)?;
        }
        post_json(
            client,
            &format!(
                "{}/sessions/{session}/evidence/{object}/complete",
                api_root(&config.api_base)
            ),
            credential,
            &EvidenceCompletionRequest {
                sha256: segment.registration.sha256.clone(),
            },
            deadline,
            config.request_timeout,
        )?
    } else {
        upload_multipart(client, segment, credential, config, deadline)?
    };
    validate_receipt(&receipt, segment)?;
    Ok(receipt)
}

fn upload_multipart(
    client: &Client,
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
    deadline: Instant,
) -> Result<EvidenceReceipt, UploadError> {
    let session = segment.session_id;
    let object = segment.registration.object_id;
    let root = api_root(&config.api_base);
    let path = format!("{root}/sessions/{session}/evidence/{object}/multipart");
    let started: MultipartStatus = send_json(
        auth(client.post(&path), credential).timeout(remaining(deadline, config.request_timeout)?),
    )?;
    validate_multipart_status(&started, object, segment.registration.size_bytes)?;
    if started.state == "completed" {
        return complete_multipart(client, segment, credential, config, deadline);
    }
    let status: MultipartStatus = send_json(
        auth(client.get(&path), credential).timeout(remaining(deadline, config.request_timeout)?),
    )?;
    validate_multipart_status(&status, object, segment.registration.size_bytes)?;
    let existing: HashMap<i32, (i64, String)> = status
        .parts
        .into_iter()
        .map(|part| (part.part_number, (part.size_bytes, part.etag)))
        .collect();
    let count = segment.registration.size_bytes.div_ceil(PART_BYTES);
    let mut file = File::open(&segment.path)?;

    for number in 1..=count {
        let offset = (number - 1) * PART_BYTES;
        let len = (segment.registration.size_bytes - offset).min(PART_BYTES) as usize;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0_u8; len];
        file.read_exact(&mut bytes)?;
        let md5 = STANDARD.encode(Md5::digest(&bytes));
        let expected_etag =
            hex::encode(STANDARD.decode(&md5).map_err(|_| {
                UploadError::Protocol("local multipart digest encoding failed".into())
            })?);
        let part_number = i32::try_from(number)
            .map_err(|_| UploadError::Protocol("multipart part count exceeds API limit".into()))?;
        let part_url = format!("{path}/parts");
        let upload: MultipartPartUpload = post_json(
            client,
            &part_url,
            credential,
            &SignPartRequest {
                part_number,
                content_md5: md5,
            },
            deadline,
            config.request_timeout,
        )?;
        if upload.object_id != object
            || upload.part_number != part_number
            || upload.size_bytes != len as i64
        {
            return Err(UploadError::Protocol(
                "signed part metadata does not match local part".into(),
            ));
        }
        if let Some((size, etag)) = existing.get(&part_number) {
            if *size != len as i64 {
                return Err(UploadError::Protocol(format!(
                    "stored multipart part {part_number} has an unexpected size"
                )));
            }
            // Re-upload a part if the provider reports the right length but a
            // different digest. The same part number and immutable MD5
            // reservation make the replacement safe and deterministic.
            if etag.eq_ignore_ascii_case(&expected_etag) {
                continue;
            }
        }
        let mut request = client.put(&upload.upload_url);
        for (name, value) in upload.required_headers {
            request = request.header(name, value);
        }
        let response = request
            .timeout(remaining(deadline, config.request_timeout)?)
            .body(bytes)
            .send()?;
        ensure_success(response)?;
    }

    complete_multipart(client, segment, credential, config, deadline)
}

fn complete_multipart(
    client: &Client,
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
    deadline: Instant,
) -> Result<EvidenceReceipt, UploadError> {
    post_json(
        client,
        &format!(
            "{}/sessions/{}/evidence/{}/multipart/complete",
            api_root(&config.api_base),
            segment.session_id,
            segment.registration.object_id
        ),
        credential,
        &EvidenceCompletionRequest {
            sha256: segment.registration.sha256.clone(),
        },
        deadline,
        config.request_timeout,
    )
}

#[derive(Debug, Deserialize)]
struct MultipartStatus {
    object_id: Uuid,
    state: String,
    part_size_bytes: i64,
    expected_parts: i32,
    parts: Vec<MultipartPart>,
}

#[derive(Debug, Deserialize)]
struct MultipartPart {
    part_number: i32,
    size_bytes: i64,
    #[allow(dead_code)]
    etag: String,
}

#[derive(Debug, Serialize)]
struct SignPartRequest {
    part_number: i32,
    content_md5: String,
}

#[derive(Debug, Deserialize)]
struct MultipartPartUpload {
    object_id: Uuid,
    part_number: i32,
    size_bytes: i64,
    upload_url: String,
    #[allow(dead_code)]
    expires_at: i64,
    required_headers: std::collections::BTreeMap<String, String>,
}

fn validate_multipart_status(
    status: &MultipartStatus,
    object_id: Uuid,
    size: u64,
) -> Result<(), UploadError> {
    let expected = size.div_ceil(PART_BYTES) as i32;
    if status.object_id != object_id
        || status.part_size_bytes != PART_BYTES as i64
        || status.expected_parts != expected
        || (status.state != "active" && status.state != "completed")
    {
        return Err(UploadError::Protocol(
            "multipart status conflicts with the registered segment".into(),
        ));
    }
    Ok(())
}

fn validate_receipt(
    receipt: &EvidenceReceipt,
    segment: &FinalizedSegment,
) -> Result<(), UploadError> {
    if receipt.object_id != segment.registration.object_id
        || !matches!(&receipt.state, EvidenceState::Verified)
        || receipt.size_bytes != segment.registration.size_bytes
        || receipt.sha256 != segment.registration.sha256
    {
        return Err(UploadError::Protocol(
            "server receipt does not match the finalized segment".into(),
        ));
    }
    Ok(())
}

fn post_json<T: Serialize, R: DeserializeOwned>(
    client: &Client,
    url: &str,
    credential: &str,
    body: &T,
    deadline: Instant,
    request_timeout: Duration,
) -> Result<R, UploadError> {
    let request = auth(client.post(url), credential)
        .json(body)
        .timeout(remaining(deadline, request_timeout)?);
    send_json(request)
}

fn send_json<R: DeserializeOwned>(request: RequestBuilder) -> Result<R, UploadError> {
    let response = request.send()?;
    let response = ensure_success(response)?;
    Ok(response.json()?)
}

fn ensure_success(response: Response) -> Result<Response, UploadError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let message = response.text().unwrap_or_default();
    Err(UploadError::Status {
        status,
        message: message.chars().take(512).collect(),
    })
}

fn auth(request: RequestBuilder, credential: &str) -> RequestBuilder {
    request.bearer_auth(credential)
}

fn api_root(api_base: &str) -> String {
    api_base.trim_end_matches('/').to_owned()
}

fn validate_api_base(api_base: &str) -> Result<(), UploadError> {
    let url = reqwest::Url::parse(api_base)
        .map_err(|_| UploadError::Protocol("API base URL is invalid".into()))?;
    let host = url.host_str().unwrap_or_default();
    let local_http =
        url.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
    if (url.scheme() != "https" && !local_http)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(UploadError::Protocol(
            "API base must use HTTPS (HTTP is allowed only for loopback tests) and contain no credentials, query, or fragment".into(),
        ));
    }
    Ok(())
}

fn remaining(deadline: Instant, request_timeout: Duration) -> Result<Duration, UploadError> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .ok_or(UploadError::Deadline)?;
    if left.is_zero() {
        return Err(UploadError::Deadline);
    }
    Ok(left.min(request_timeout))
}

fn retry_delay(attempt: u32, object: Uuid) -> Duration {
    let base_ms = 250_u64.saturating_mul(1_u64 << attempt.min(5));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let salt = u64::from_le_bytes(object.as_bytes()[..8].try_into().unwrap_or([0; 8]));
    // Bounded deterministic jitter mixed with current clock noise (50%-150%).
    let spread = (nanos as u64 ^ salt ^ u64::from(attempt).wrapping_mul(0x9e37)) % base_ms.max(1);
    Duration::from_millis((base_ms / 2).saturating_add(spread))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proctoring_contracts::{CoverageRange, EvidenceReceipt, EvidenceRegistration};
    use sha2::Sha256;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{Arc, mpsc},
    };

    #[test]
    fn background_upload_batch_is_bounded_and_keeps_pending_order() {
        let pending = vec![1, 2, 3, 4, 5];
        assert_eq!(bounded_upload_batch(&pending, 2), &[1, 2]);
        assert_eq!(pending, vec![1, 2, 3, 4, 5]);
        assert_eq!(bounded_upload_batch(&pending, usize::MAX), &pending);
    }

    #[test]
    fn background_sync_acknowledges_only_one_event_batch_per_poll() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("proctoring-event-poll-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut local_journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        local_journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        for sequence in 1..=101 {
            local_journal
                .append_event(
                    session,
                    sequence,
                    "session.heartbeat",
                    sequence * 1_000,
                    b"{}",
                )
                .unwrap();
        }
        let journal = Mutex::new(local_journal);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_test_request(&mut stream);
            let batch: EventBatch =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(batch.events.len(), 100);
            assert_eq!(batch.events.first().unwrap().sequence, 1);
            assert_eq!(batch.events.last().unwrap().sequence, 100);
            let body = br#"{"acknowledged_sequence":100}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        });

        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        let report = upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert_eq!(report.acknowledged_events, Some(100));
        let remaining = journal
            .lock()
            .unwrap()
            .pending_session_events(session, 100)
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].sequence, 101);
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn api_base_requires_https_except_for_loopback_tests() {
        assert!(validate_api_base("https://proctoring.example/v1").is_ok());
        assert!(validate_api_base("http://127.0.0.1:8080/v1").is_ok());
        assert!(validate_api_base("http://proctoring.example/v1").is_err());
        assert!(validate_api_base("https://user:pass@proctoring.example/v1").is_err());
    }

    #[test]
    fn event_batch_retry_reuses_content_and_acknowledges_durably() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("proctoring-events-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut local_journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        local_journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        local_journal
            .append_event(
                session,
                1,
                "session.started",
                1_000,
                br#"{"policy_version":1}"#,
            )
            .unwrap();
        let journal = Arc::new(Mutex::new(local_journal));
        let (request_tx, request_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut final_line = String::new();
            let mut authorization = String::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                requests.push(request.split_once("\r\n\r\n").unwrap().1.to_owned());
                final_line = request.lines().next().unwrap_or_default().to_owned();
                authorization = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or_default()
                    .to_owned();
                if attempt == 1 {
                    let body = br#"{"acknowledged_sequence":1}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .unwrap();
                    stream.write_all(body).unwrap();
                } else {
                    request_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            }
            let batch: EventBatch = serde_json::from_str(&requests[0]).unwrap();
            assert_eq!(batch.events.len(), 1);
            assert_eq!(batch.events[0].sequence, 1);
            assert_eq!(batch.events[0].kind, "session.started");
            assert_eq!(batch.events[0].payload["policy_version"], 1);
            assert_eq!(requests[0], requests[1]);
            (final_line, authorization)
        });

        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 2;
        let sync_journal = Arc::clone(&journal);
        let sync_config = config.clone();
        let sync = thread::spawn(move || {
            sync_pending_events(&sync_journal, session, "session-token", &sync_config)
        });
        request_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            journal.try_lock().is_ok(),
            "network wait held the SQLite journal lock"
        );
        release_tx.send(()).unwrap();
        assert_eq!(sync.join().unwrap().unwrap(), Some(1));
        assert!(
            journal
                .lock()
                .unwrap()
                .pending_session_events(session, 100)
                .unwrap()
                .is_empty()
        );
        let (first_line, authorization) = server.join().unwrap();
        assert!(first_line.starts_with(&format!("POST /v1/sessions/{session}/events ")));
        assert_eq!(authorization, "authorization: Bearer session-token");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn continuous_segment_upload_does_not_complete_the_session() {
        let dir = std::env::temp_dir().join(format!("proctoring-continuous-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Uuid::new_v4();
        let mut local_journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        local_journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        local_journal
            .record_coverage(
                session,
                &CoverageRange {
                    source_id: "display:1".into(),
                    started_at_ms: 1,
                    ended_at_ms: 30_001,
                    state: proctoring_contracts::CoverageState::Captured,
                },
            )
            .unwrap();
        let journal = Mutex::new(local_journal);
        let report = upload_pending(
            &journal,
            session,
            "session-token",
            &UploadConfig::new("https://proctoring.example/v1"),
        )
        .unwrap();
        assert!(report.confirmed.is_empty());
        assert!(report.failed.is_empty());
        let proposals: i64 = journal
            .lock()
            .unwrap()
            .db
            .query_row(
                "SELECT count(*) FROM local_manifest_proposals WHERE session_id=?1",
                [session.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(proposals, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn direct_upload_registers_puts_and_confirms_receipt() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = b"bounded media segment".to_vec();
        let sha256 = hex::encode(Sha256::digest(&media));
        let expected_md5 = STANDARD.encode(Md5::digest(&media));
        let expected_sha256 = sha256.clone();
        let media_size = media.len();
        let (tx, rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for step in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default().to_owned();
                let authorization = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or_default()
                    .to_owned();
                let response = match step {
                    0 => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/put\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    ),
                    1 => String::new(),
                    _ => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"verified\",\"size_bytes\":{media_size},\"sha256\":\"{expected_sha256}\",\"integrity_verification\":{{\"object_size\":\"provider_verified\",\"storage_checksum\":{{\"method\":\"provider_sha256_full_object\",\"value\":\"{expected_sha256}\"}},\"whole_object_sha256\":\"provider_verified\"}},\"verified_at\":1,\"media_validation_status\":\"pending\",\"review_status\":\"pending\"}}"
                    ),
                };
                let (status, content_type) = if step == 0 || step == 2 {
                    ("200 OK", "application/json")
                } else {
                    ("200 OK", "application/octet-stream")
                };
                let body = response.as_bytes();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
                tx.send((first_line, authorization)).unwrap();
            }
        });

        let dir = std::env::temp_dir().join(format!("proctoring-upload-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("segment.bin");
        std::fs::write(&path, &media).unwrap();
        let segment = FinalizedSegment {
            session_id: session,
            registration: EvidenceRegistration {
                object_id: object,
                source_id: "screen:0".into(),
                segment_index: 0,
                started_at_ms: 10,
                ended_at_ms: 20,
                size_bytes: media.len() as u64,
                content_type: "application/octet-stream".into(),
                sha256: sha256.clone(),
                content_md5: expected_md5,
            },
            path,
        };
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 1;
        let receipt = upload_with_retries(&segment, "session-token", &config).unwrap();
        assert_eq!(receipt.object_id, object);
        assert_eq!(receipt.sha256, sha256);
        let requests: Vec<_> = rx.try_iter().collect();
        server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.starts_with("POST /v1/sessions/"));
        assert!(requests[1].0.starts_with("PUT /put "));
        assert!(requests[2].0.contains("/complete "));
        assert_eq!(requests[0].1, "authorization: Bearer session-token");
        assert!(requests[1].1.is_empty());
        assert_eq!(requests[2].1, "authorization: Bearer session-token");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_recovers_when_server_committed_upload_but_completion_response_was_lost() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = b"response lost after durable storage confirmation".to_vec();
        let sha256 = hex::encode(Sha256::digest(&media));
        let expected_sha256 = sha256.clone();
        let media_size = media.len();
        let server = thread::spawn(move || {
            for step in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default().to_owned();
                let body = match step {
                    0 => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/put\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    ),
                    1 => String::new(),
                    2 => {
                        assert!(first_line.contains("/complete "));
                        // Model the server committing verification, then losing
                        // the response before the client can persist its receipt.
                        continue;
                    }
                    3 => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"verified\",\"required_headers\":{{}}}}"
                    ),
                    _ => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"verified\",\"size_bytes\":{media_size},\"sha256\":\"{expected_sha256}\",\"integrity_verification\":{{\"object_size\":\"provider_verified\",\"storage_checksum\":{{\"method\":\"provider_sha256_full_object\",\"value\":\"{expected_sha256}\"}},\"whole_object_sha256\":\"provider_verified\"}},\"verified_at\":1,\"media_validation_status\":\"pending\",\"review_status\":\"pending\"}}"
                    ),
                };
                let content_type = if step == 1 {
                    "application/octet-stream"
                } else {
                    "application/json"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body.as_bytes()).unwrap();
            }
        });

        let dir =
            std::env::temp_dir().join(format!("proctoring-restart-upload-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("journal.sqlite");
        let media_root = dir.join("media");
        let mut local_journal = Journal::open_with_media_root(&db_path, &media_root).unwrap();
        local_journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        local_journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                31_000,
                "video/mp4",
                std::io::Cursor::new(media),
            )
            .unwrap();
        let journal = Mutex::new(local_journal);
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 1;

        let first = upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert_eq!(first.failed.len(), 1);
        assert!(first.confirmed.is_empty());
        drop(journal);

        let recovered = Mutex::new(Journal::open_with_media_root(&db_path, &media_root).unwrap());
        assert_eq!(
            recovered
                .lock()
                .unwrap()
                .segment_receipt(object)
                .unwrap()
                .state,
            "finalized"
        );
        let second = upload_pending_batch(&recovered, session, "session-token", &config).unwrap();
        assert_eq!(second.confirmed, vec![object]);
        assert!(second.failed.is_empty());
        assert_eq!(
            recovered
                .lock()
                .unwrap()
                .segment_receipt(object)
                .unwrap()
                .state,
            "confirmed"
        );
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manifest_retry_recovers_a_lost_first_response_with_the_same_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("proctoring-manifest-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        let segment = journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                31_000,
                "video/mp4",
                std::io::Cursor::new(b"proposed media"),
            )
            .unwrap();
        journal.mark_upload_started(object).unwrap();
        journal
            .confirm_upload(&EvidenceReceipt {
                object_id: object,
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
            })
            .unwrap();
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
        let manifest_id = proposal.request.manifest_id;
        let sha256 = proposal.sha256.clone();
        let (tx, rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let body = request
                    .split_once("\r\n\r\n")
                    .map(|(_, body)| body.to_owned())
                    .unwrap_or_default();
                tx.send(body).unwrap();
                if attempt == 1 {
                    let response = format!(
                        "{{\"manifest_id\":\"{manifest_id}\",\"object_count\":1,\"manifest_sha256\":\"{sha256}\",\"capture_status\":\"complete\",\"storage_status\":\"complete\",\"media_validation_status\":\"pending\",\"review_status\":\"pending\",\"completed_at\":1700000001}}"
                    );
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response.len(),
                        response
                    )
                    .unwrap();
                }
                // Dropping the first accepted connection simulates the server
                // committing the request while the response is lost.
            }
        });

        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 3;
        let receipt =
            complete_manifest_with_retries(&proposal, session, "session-token", &config).unwrap();
        journal
            .confirm_manifest(session, &receipt, &[object])
            .unwrap();
        let submitted: Vec<_> = rx.try_iter().collect();
        server.join().unwrap();
        assert_eq!(submitted.len(), 2);
        assert_eq!(submitted[0], submitted[1]);
        assert!(submitted[0].contains(&manifest_id.to_string()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn read_test_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let expected_body = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + expected_body {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}
