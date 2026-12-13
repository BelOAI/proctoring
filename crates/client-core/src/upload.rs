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
    collections::{HashMap, VecDeque},
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

const PART_BYTES: u64 = 8 * 1024 * 1024;
const DIRECT_LIMIT_BYTES: u64 = PART_BYTES;
const SIGNED_URL_MIN_REMAINING_SECS: i64 = 30;
const GLOBAL_UPLOAD_SLOTS: usize = 2;

static UPLOAD_LIMITER: OnceLock<UploadLimiter> = OnceLock::new();

#[derive(Default)]
struct UploadLimiterState {
    active: usize,
    #[cfg(feature = "ci-fault-injection")]
    peak_active: usize,
    next_ticket: u64,
    waiting: VecDeque<u64>,
}

struct UploadLimiter {
    state: Mutex<UploadLimiterState>,
    changed: Condvar,
}

impl UploadLimiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(UploadLimiterState::default()),
            changed: Condvar::new(),
        }
    }

    fn acquire(&self) -> UploadPermit<'_> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.waiting.push_back(ticket);
        loop {
            if state.active < GLOBAL_UPLOAD_SLOTS && state.waiting.front() == Some(&ticket) {
                state.waiting.pop_front();
                state.active += 1;
                #[cfg(feature = "ci-fault-injection")]
                {
                    state.peak_active = state.peak_active.max(state.active);
                }
                // A second free slot may be available, so wake the next FIFO
                // waiter rather than waiting for this transfer to finish.
                self.changed.notify_all();
                return UploadPermit { limiter: self };
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

struct UploadPermit<'a> {
    limiter: &'a UploadLimiter,
}

impl Drop for UploadPermit<'_> {
    fn drop(&mut self) {
        let mut state = self
            .limiter
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        self.limiter.changed.notify_all();
    }
}

fn acquire_upload_slot() -> UploadPermit<'static> {
    UPLOAD_LIMITER.get_or_init(UploadLimiter::new).acquire()
}

/// Observed high-water mark of simultaneous transfers in the CI process.
#[cfg(feature = "ci-fault-injection")]
pub fn observed_peak_upload_slots() -> usize {
    UPLOAD_LIMITER
        .get_or_init(UploadLimiter::new)
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .peak_active
}

/// Live transfer information is process-local. Only journal receipts are durable.
#[derive(Clone, Debug, Default)]
pub struct UploadProgress(Arc<Mutex<HashMap<Uuid, ActiveUpload>>>);

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferSnapshot {
    pub active_segments: usize,
    pub sending_segments: usize,
    pub transferred_bytes: u64,
    pub bytes_per_second: u64,
}

#[derive(Debug)]
struct ActiveUpload {
    session: Uuid,
    writer: Option<Uuid>,
    bytes: u64,
    started: Instant,
    samples: VecDeque<(Instant, u64)>,
}

const RATE_WINDOW: Duration = Duration::from_secs(4);

impl UploadProgress {
    fn start(&self, segment: &FinalizedSegment) -> Transfer {
        let id = segment.registration.object_id;
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                id,
                ActiveUpload {
                    session: segment.session_id,
                    writer: None,
                    bytes: 0,
                    started: Instant::now(),
                    samples: VecDeque::new(),
                },
            );
        Transfer {
            tracker: self.clone(),
            id,
        }
    }

    pub fn snapshot(&self, session: Uuid) -> TransferSnapshot {
        let now = Instant::now();
        let active = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut snapshot = TransferSnapshot::default();
        for upload in active.values().filter(|upload| upload.session == session) {
            snapshot.active_segments += 1;
            snapshot.transferred_bytes = snapshot.transferred_bytes.saturating_add(upload.bytes);
            if upload.writer.is_some() {
                snapshot.sending_segments += 1;
                let span = now
                    .saturating_duration_since(upload.started)
                    .min(RATE_WINDOW);
                if span >= Duration::from_millis(500) {
                    let bytes = upload
                        .samples
                        .iter()
                        .filter(|(at, _)| now.saturating_duration_since(*at) <= RATE_WINDOW)
                        .map(|(_, bytes)| *bytes)
                        .sum::<u64>();
                    snapshot.bytes_per_second = snapshot
                        .bytes_per_second
                        .saturating_add((bytes as f64 / span.as_secs_f64()) as u64);
                }
            }
        }
        snapshot
    }
}

struct Transfer {
    tracker: UploadProgress,
    id: Uuid,
}

impl Transfer {
    fn update(&self, f: impl FnOnce(&mut ActiveUpload)) {
        if let Some(upload) = self
            .tracker
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(&self.id)
        {
            f(upload);
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.tracker
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
    }
}

struct ProgressReader<R> {
    reader: R,
    progress: UploadProgress,
    id: Uuid,
    writer: Uuid,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buf)?;
        if count > 0 {
            let now = Instant::now();
            if let Some(upload) = self
                .progress
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_mut(&self.id)
                .filter(|upload| upload.writer == Some(self.writer))
            {
                upload.bytes = upload.bytes.saturating_add(count as u64);
                upload
                    .samples
                    .retain(|(at, _)| now.saturating_duration_since(*at) <= RATE_WINDOW);
                if let Some((_, bytes)) = upload.samples.back_mut().filter(|(at, _)| {
                    now.saturating_duration_since(*at) < Duration::from_millis(200)
                }) {
                    *bytes += count as u64;
                } else {
                    upload.samples.push_back((now, count as u64));
                }
            }
        }
        Ok(count)
    }
}

fn send_storage(
    request: RequestBuilder,
    reader: impl Read + Send + 'static,
    size: u64,
    expires_at: i64,
    transfer: Option<&Transfer>,
) -> Result<(), UploadError> {
    let body = if let Some(transfer) = transfer {
        let writer = Uuid::new_v4();
        transfer.update(|upload| {
            if upload.samples.is_empty() {
                upload.started = Instant::now();
            }
            upload.writer = Some(writer);
        });
        Body::sized(
            ProgressReader {
                reader,
                progress: transfer.tracker.clone(),
                id: transfer.id,
                writer,
            },
            size,
        )
    } else {
        Body::sized(reader, size)
    };
    let result = request
        .body(body)
        .send()
        .map_err(|_| UploadError::StorageUnavailable)
        .and_then(|response| ensure_storage_success(response, expires_at));
    if let Some(transfer) = transfer {
        transfer.update(|upload| upload.writer = None);
    }
    result.map(|_| ())
}

fn send_api_relay(
    request: RequestBuilder,
    reader: impl Read + Send + 'static,
    size: u64,
    deadline: Instant,
    config: &UploadConfig,
    transfer: Option<&Transfer>,
) -> Result<(), UploadError> {
    let timeout = remaining(deadline, config.request_timeout)?;
    let body = if let Some(transfer) = transfer {
        let writer = Uuid::new_v4();
        transfer.update(|upload| {
            if upload.samples.is_empty() {
                upload.started = Instant::now();
            }
            upload.writer = Some(writer);
        });
        Body::sized(
            ProgressReader {
                reader,
                progress: transfer.tracker.clone(),
                id: transfer.id,
                writer,
            },
            size,
        )
    } else {
        Body::sized(reader, size)
    };
    let response = request.timeout(timeout).body(body).send();
    if let Some(transfer) = transfer {
        transfer.update(|upload| upload.writer = None);
    }
    let response = response.map_err(|_| UploadError::StorageUnavailable)?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(UploadError::Status {
            status: response.status().as_u16(),
            message: "API upload relay rejected the evidence bytes".into(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UploadTransport {
    #[default]
    Direct,
    ApiRelay,
}

#[derive(Clone, Debug)]
pub struct UploadConfig {
    /// API root, for example `https://proctoring.example/v1`.
    pub api_base: String,
    /// API relay remains unused unless this is explicitly selected.
    pub transport: UploadTransport,
    pub evidence_host: Option<&'static str>,
    /// Optional API relay root, for example `https://upload.example/v1`.
    pub relay_base_url: Option<String>,
    /// Per-request timeout; each request is also capped by the operation deadline.
    pub request_timeout: Duration,
    /// Whole-object deadline, including retry backoff.
    pub operation_timeout: Duration,
    pub max_attempts: u32,
    /// Number of distinct finalized segments uploaded simultaneously; capped at two.
    pub max_concurrent: usize,
    pub progress: Option<UploadProgress>,
}

impl UploadConfig {
    pub fn new(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            transport: UploadTransport::Direct,
            evidence_host: None,
            relay_base_url: None,
            request_timeout: Duration::from_secs(30),
            operation_timeout: Duration::from_secs(15 * 60),
            max_attempts: 6,
            max_concurrent: 2,
            progress: None,
        }
    }

    pub fn use_api_relay(&mut self, relay_base_url: impl Into<String>) {
        self.transport = UploadTransport::ApiRelay;
        self.relay_base_url = Some(relay_base_url.into());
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
    #[error("signed storage URL expired or was rejected after expiry")]
    ExpiredUploadUrl,
    #[error(
        "Could not reach the evidence storage. Check whether your network allows access to it."
    )]
    StorageUnavailable,
    #[error("The evidence storage returned HTTP {0}. Check your network or ask your organizer.")]
    StorageStatus(u16),
    #[error("session cannot be completed while evidence segments remain unconfirmed")]
    PendingEvidence,
    #[error("upload worker panicked")]
    WorkerPanic,
    #[error("local journal lock is unavailable")]
    JournalLock,
}

impl UploadError {
    pub fn reason(&self, fallback: crate::FailureReason) -> crate::FailureReason {
        use crate::FailureReason;
        match self {
            Self::Http(_) | Self::Deadline => FailureReason::ServerUnavailable,
            Self::Status { status, .. } => FailureReason::ServerStatus { status: *status },
            Self::Io(_) => FailureReason::LocalEvidenceUnreadable,
            Self::ExpiredUploadUrl => FailureReason::UploadUrlExpired,
            Self::StorageUnavailable => FailureReason::StorageUnavailable,
            Self::StorageStatus(status) => FailureReason::StorageStatus { status: *status },
            Self::PendingEvidence => FailureReason::PendingEvidence,
            _ => fallback,
        }
    }

    /// Avoid storing signed URLs, response bodies, or local file paths in the journal.
    pub fn diagnostic(&self) -> String {
        match self {
            Self::Http(error) => format!(
                "Could not reach the Proctoring service (timeout: {}, connection: {}).",
                error.is_timeout(),
                error.is_connect()
            ),
            Self::Status { status, .. } => {
                format!("The Proctoring service returned HTTP {status}.")
            }
            Self::Io(error) => format!("Could not read the local evidence file: {}", error.kind()),
            error => error.to_string(),
        }
    }

    /// Whether a later upload-queue pass may succeed without changing the request.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http(_) | Self::Deadline | Self::ExpiredUploadUrl | Self::StorageUnavailable => {
                true
            }
            Self::StorageStatus(status) => {
                *status == 403
                    || *status == 407
                    || *status == 408
                    || *status == 429
                    || *status >= 500
            }
            Self::Status { status, .. } => *status == 408 || *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
pub struct UploadReport {
    pub confirmed: Vec<Uuid>,
    pub failed: Vec<(Uuid, String)>,
    /// Failed objects whose last error can succeed on a later queue pass.
    pub retryable_failed: Vec<Uuid>,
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
    validate_upload_config(config)?;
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
            Err(error) if error.is_retryable() && attempt + 1 < attempts => {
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

/// Claim and transfer one due object. Claiming under the journal lock makes
/// independent upload workers safe to run against the same session.
pub fn upload_next_ready(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<Option<UploadReport>, UploadError> {
    validate_upload_config(config)?;
    let segment = {
        let mut journal = lock_journal(journal)?;
        let Some(segment) = journal.ready_uploads(session_id, 1)?.pop() else {
            return Ok(None);
        };
        journal.mark_upload_started(segment.registration.object_id)?;
        segment
    };
    let mut attempt = config.clone();
    attempt.max_attempts = 1;
    let (object_id, failure, retryable) =
        transfer_claimed(journal, &segment, credential, &attempt)?;
    let mut report = UploadReport::default();
    match failure {
        Some(message) => {
            report.failed.push((object_id, message));
            if retryable {
                report.retryable_failed.push(object_id);
            }
        }
        None => report.confirmed.push(object_id),
    }
    Ok(Some(report))
}

fn transfer_claimed(
    journal: &Mutex<Journal>,
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
) -> Result<(Uuid, Option<String>, bool), UploadError> {
    let id = segment.registration.object_id;
    let transfer = config
        .progress
        .as_ref()
        .map(|progress| progress.start(segment));
    let result = upload_with_retries(segment, credential, config, transfer.as_ref());
    drop(transfer);
    let result = result.and_then(|receipt| {
        lock_journal(journal)?.confirm_upload(&receipt)?;
        Ok(())
    });
    match result {
        Ok(()) => Ok((id, None, false)),
        Err(error) => {
            let retryable = error.is_retryable();
            let message = error.diagnostic();
            lock_journal(journal)?.record_upload_failure_with_reason(
                id,
                &message,
                error.reason(crate::FailureReason::UploadFailed),
            )?;
            Ok((id, Some(message), retryable))
        }
    }
}

fn upload_pending_limited(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
    max_segments: usize,
    max_event_batches: Option<usize>,
) -> Result<UploadReport, UploadError> {
    validate_upload_config(config)?;
    let acknowledged_events =
        sync_event_batches(journal, session_id, credential, config, max_event_batches)?;
    let width = config.max_concurrent.clamp(1, 2);
    let mut report = UploadReport::default();
    let mut remaining = max_segments;

    while remaining > 0 {
        // Claim only the batch about to be dispatched. Claiming the entire
        // backlog up front can strand never-started rows in `uploading` if a
        // later worker batch exits on a journal or thread error.
        let batch = {
            let mut journal = lock_journal(journal)?;
            let segments = journal.ready_uploads(session_id, width.min(remaining))?;
            for segment in &segments {
                journal.mark_upload_started(segment.registration.object_id)?;
            }
            segments
        };
        if batch.is_empty() {
            break;
        }
        remaining = remaining.saturating_sub(batch.len());
        let mut jobs = Vec::with_capacity(batch.len());
        for segment in &batch {
            jobs.push((segment.clone(), credential.to_owned()));
        }
        let outcomes = thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(segment, credential)| {
                    let object_id = segment.registration.object_id;
                    let mut config = config.clone();
                    if max_event_batches.is_some() {
                        config.max_attempts = 1;
                    }
                    (
                        object_id,
                        scope.spawn(move || {
                            transfer_claimed(journal, &segment, &credential, &config)
                        }),
                    )
                })
                .collect();
            handles
                .into_iter()
                .map(|(object_id, handle)| join_transfer_worker(journal, object_id, handle.join()))
                .collect::<Vec<_>>()
        });
        for outcome in outcomes {
            let (object_id, failure, retryable) = outcome?;
            match failure {
                Some(message) => {
                    report.failed.push((object_id, message));
                    if retryable {
                        report.retryable_failed.push(object_id);
                    }
                }
                None => report.confirmed.push(object_id),
            }
        }
    }
    report.acknowledged_events = acknowledged_events;
    Ok(report)
}

fn join_transfer_worker(
    journal: &Mutex<Journal>,
    object_id: Uuid,
    outcome: thread::Result<Result<(Uuid, Option<String>, bool), UploadError>>,
) -> Result<(Uuid, Option<String>, bool), UploadError> {
    match outcome {
        Ok(outcome) => outcome,
        Err(_) => {
            let message = UploadError::WorkerPanic.to_string();
            // A panic may have happened while a worker held the journal lock
            // while committing its receipt. SQLite transactions roll back on
            // unwind, so recover the poisoned mutex and durably release this
            // claim for its normal backoff/retry path.
            let mut guard = match journal.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    let guard = poisoned.into_inner();
                    journal.clear_poison();
                    guard
                }
            };
            guard.record_upload_failure(object_id, &message)?;
            Ok((object_id, Some(message), false))
        }
    }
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
    if !report.failed.is_empty() {
        return Err(UploadError::PendingEvidence);
    }
    seal_received_session(journal, session_id, credential, config)
}

/// Seal only after every media object has a durable receipt. Desktop callers
/// leave transfers to the same queue used during recording.
pub fn seal_received_session(
    journal: &Mutex<Journal>,
    session_id: Uuid,
    credential: &str,
    config: &UploadConfig,
) -> Result<SessionManifestReceipt, UploadError> {
    if !lock_journal(journal)?
        .pending_uploads_limit(session_id, 1)?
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
    validate_upload_config(config)?;
    let deadline = Instant::now() + config.operation_timeout;
    let client = Client::builder()
        .connect_timeout(
            config
                .request_timeout
                .min(config.operation_timeout)
                .min(Duration::from_secs(8)),
        )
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
            Err(error) if error.is_retryable() && attempt + 1 < attempts => {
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
    transfer: Option<&Transfer>,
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
        // Hold a global slot only while doing network work. Release it before
        // retry backoff so another ready session can use the capacity.
        if let Some(transfer) = transfer {
            transfer.update(|upload| {
                upload.bytes = 0;
                upload.samples.clear();
            });
        }
        let attempt_result = {
            let _upload_slot = acquire_upload_slot();
            upload_once(&client, segment, credential, config, deadline, transfer)
        };
        match attempt_result {
            Ok(receipt) => return Ok(receipt),
            Err(error) if error.is_retryable() && attempt + 1 < attempts => {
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
    transfer: Option<&Transfer>,
) -> Result<EvidenceReceipt, UploadError> {
    // Verify the durable file against the journal before asking the server to
    // allocate an object or issuing any storage credentials. This catches
    // local corruption and stale path replacement without uploading bytes the
    // server is guaranteed to reject.
    verify_local_segment(segment)?;
    let session = segment.session_id;
    let object = segment.registration.object_id;
    let transport_query = match config.transport {
        UploadTransport::Direct => "",
        UploadTransport::ApiRelay => "?transport=api_relay",
    };
    let registered: EvidenceUpload = post_json(
        client,
        &format!(
            "{}/sessions/{session}/evidence{transport_query}",
            api_root(&config.api_base)
        ),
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
    } else if config.transport == UploadTransport::ApiRelay {
        if segment.registration.size_bytes <= DIRECT_LIMIT_BYTES {
            let url = format!(
                "{}/sessions/{session}/evidence/{object}/relay",
                relay_root(config)?
            );
            send_api_relay(
                client.put(url),
                File::open(&segment.path)?,
                segment.registration.size_bytes,
                deadline,
                config,
                transfer,
            )?;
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
            upload_multipart(client, segment, credential, config, deadline, transfer)?
        }
    } else if segment.registration.size_bytes <= DIRECT_LIMIT_BYTES {
        if matches!(&registered.state, EvidenceState::Uploading) {
            let url = registered.upload_url.as_deref().ok_or_else(|| {
                UploadError::Protocol("uploading registration omitted upload_url".into())
            })?;
            let expires_at = registered.expires_at.ok_or_else(|| {
                UploadError::Protocol("uploading registration omitted URL expiry".into())
            })?;
            ensure_signed_url_fresh(Some(expires_at))?;
            validate_evidence_url(config, url)?;
            let mut request = client.put(url);
            for (name, value) in &registered.required_headers {
                request = request.header(name, value);
            }
            send_storage(
                request.timeout(remaining(deadline, config.request_timeout)?),
                File::open(&segment.path)?,
                segment.registration.size_bytes,
                expires_at,
                transfer,
            )?;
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
        upload_multipart(client, segment, credential, config, deadline, transfer)?
    };
    validate_receipt(&receipt, segment)?;
    Ok(receipt)
}

fn verify_local_segment(segment: &FinalizedSegment) -> Result<(), UploadError> {
    let mut file = File::open(&segment.path)?;
    let metadata = file.metadata()?;
    if metadata.len() != segment.registration.size_bytes as u64 {
        return Err(UploadError::Protocol(
            "local finalized segment size differs from its durable registration".into(),
        ));
    }
    let mut digest = sha2::Sha256::new();
    let mut buffer = [0_u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if hex::encode(digest.finalize()) != segment.registration.sha256 {
        return Err(UploadError::Protocol(
            "local finalized segment checksum differs from its durable registration".into(),
        ));
    }
    Ok(())
}

fn upload_multipart(
    client: &Client,
    segment: &FinalizedSegment,
    credential: &str,
    config: &UploadConfig,
    deadline: Instant,
    transfer: Option<&Transfer>,
) -> Result<EvidenceReceipt, UploadError> {
    let session = segment.session_id;
    let object = segment.registration.object_id;
    let root = api_root(&config.api_base);
    let path = format!("{root}/sessions/{session}/evidence/{object}/multipart");
    let started: MultipartStatus = send_json(
        auth(client.post(&path), credential).timeout(remaining(deadline, config.request_timeout)?),
    )?;
    validate_multipart_status(&started, object, segment.registration.size_bytes)?;
    if started.state == "completed" || started.state == "completing" {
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
                if let Some(transfer) = transfer {
                    transfer.update(|upload| upload.bytes += len as u64);
                }
                continue;
            }
        }
        match config.transport {
            UploadTransport::Direct => {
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
                ensure_signed_url_fresh(Some(upload.expires_at))?;
                validate_evidence_url(config, &upload.upload_url)?;
                let mut request = client.put(&upload.upload_url);
                for (name, value) in upload.required_headers {
                    request = request.header(name, value);
                }
                send_storage(
                    request.timeout(remaining(deadline, config.request_timeout)?),
                    Cursor::new(bytes),
                    len as u64,
                    upload.expires_at,
                    transfer,
                )?;
            }
            UploadTransport::ApiRelay => {
                let relay_url = format!(
                    "{}/sessions/{session}/evidence/{object}/multipart/parts/{part_number}/relay",
                    relay_root(config)?
                );
                let request = auth(client.put(relay_url), credential).header("content-md5", md5);
                send_api_relay(
                    request,
                    Cursor::new(bytes),
                    len as u64,
                    deadline,
                    config,
                    transfer,
                )?;
            }
        }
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
        || !matches!(status.state.as_str(), "active" | "completing" | "completed")
    {
        return Err(UploadError::Protocol(
            "multipart status conflicts with the registered segment".into(),
        ));
    }
    let mut seen_parts = HashMap::with_capacity(status.parts.len());
    for part in &status.parts {
        if part.part_number < 1 || part.part_number > expected {
            return Err(UploadError::Protocol(
                "multipart status contains an unexpected part number".into(),
            ));
        }
        let offset = (part.part_number as u64 - 1) * PART_BYTES;
        let expected_size = (size - offset).min(PART_BYTES) as i64;
        if part.size_bytes != expected_size || seen_parts.insert(part.part_number, ()).is_some() {
            return Err(UploadError::Protocol(
                "multipart status contains a duplicate or incorrectly sized part".into(),
            ));
        }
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

fn ensure_storage_success(response: Response, expires_at: i64) -> Result<Response, UploadError> {
    let status = response.status();
    if status.as_u16() == 410
        || (matches!(status.as_u16(), 401 | 403) && !signed_url_is_fresh(expires_at))
    {
        return Err(UploadError::ExpiredUploadUrl);
    }
    if status.is_success() {
        Ok(response)
    } else {
        // S3-compatible providers return NoSuchUpload when the provider has
        // expired an upload ID and discarded its parts. Retry the object so
        // the API can reconcile the old ID and issue a replacement.
        if matches!(status.as_u16(), 400 | 404) {
            let mut body = Vec::with_capacity(1024);
            let _ = response.take(8192).read_to_end(&mut body);
            if String::from_utf8_lossy(&body).contains("NoSuchUpload") {
                return Err(UploadError::ExpiredUploadUrl);
            }
        }
        Err(UploadError::StorageStatus(status.as_u16()))
    }
}

fn ensure_signed_url_fresh(expires_at: Option<i64>) -> Result<(), UploadError> {
    match expires_at {
        Some(expires_at) if signed_url_is_fresh(expires_at) => Ok(()),
        Some(_) => Err(UploadError::ExpiredUploadUrl),
        None => Err(UploadError::Protocol(
            "uploading registration omitted URL expiry".into(),
        )),
    }
}

fn signed_url_is_fresh(expires_at: i64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64;
    expires_at.saturating_sub(now) >= SIGNED_URL_MIN_REMAINING_SECS
}

fn auth(request: RequestBuilder, credential: &str) -> RequestBuilder {
    request.bearer_auth(credential)
}

fn api_root(api_base: &str) -> String {
    api_base.trim_end_matches('/').to_owned()
}

fn relay_root(config: &UploadConfig) -> Result<String, UploadError> {
    let Some(base) = config.relay_base_url.as_deref() else {
        return Err(UploadError::Protocol(
            "API relay transport requires an explicit relay base URL".into(),
        ));
    };
    validate_api_base(base)?;
    Ok(api_root(base))
}

fn validate_evidence_url(config: &UploadConfig, raw: &str) -> Result<(), UploadError> {
    let Some(host) = config.evidence_host else {
        return Ok(());
    };
    if reqwest::Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some(host)
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url
                .query_pairs()
                .any(|(k, v)| k.eq_ignore_ascii_case("X-Amz-Signature") && !v.is_empty())
    }) {
        Ok(())
    } else {
        Err(UploadError::Protocol(
            "unexpected evidence storage destination".into(),
        ))
    }
}

#[test]
fn restrict_direct_storage_to_the_configured_account() {
    let mut config = UploadConfig::new("https://api.example/v1");
    config.evidence_host = Some("account.r2.cloudflarestorage.com");
    for (origin, ok) in [
        ("https://account.r2.cloudflarestorage.com", true),
        ("https://account.r2.cloudflarestorage.com.invalid", false),
        ("https://user@account.r2.cloudflarestorage.com", false),
        ("http://account.r2.cloudflarestorage.com", false),
        ("https://account.r2.cloudflarestorage.com:8443", false),
    ] {
        assert_eq!(
            validate_evidence_url(&config, &format!("{origin}/object?X-Amz-Signature=test"))
                .is_ok(),
            ok
        );
    }
}

fn validate_upload_config(config: &UploadConfig) -> Result<(), UploadError> {
    validate_api_base(&config.api_base)?;
    match config.transport {
        UploadTransport::Direct if config.relay_base_url.is_none() => Ok(()),
        UploadTransport::Direct => Err(UploadError::Protocol(
            "relay base URL is set while direct upload transport is selected".into(),
        )),
        UploadTransport::ApiRelay => relay_root(config).map(|_| ()),
    }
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
        sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
    };

    #[test]
    fn api_relay_transport_requires_an_explicit_valid_base_url() {
        let direct = UploadConfig::new("https://api.example/v1");
        assert!(validate_upload_config(&direct).is_ok());

        let mut relay_without_url = direct.clone();
        relay_without_url.transport = UploadTransport::ApiRelay;
        assert!(validate_upload_config(&relay_without_url).is_err());

        let mut direct_with_url = direct.clone();
        direct_with_url.relay_base_url = Some("https://relay.example/v1".into());
        assert!(validate_upload_config(&direct_with_url).is_err());

        let mut relay = direct;
        relay.use_api_relay("https://relay.example/v1");
        assert!(validate_upload_config(&relay).is_ok());
        relay.relay_base_url = Some("http://relay.example/v1".into());
        assert!(validate_upload_config(&relay).is_err());
    }

    #[test]
    fn provider_missing_upload_id_is_retryable_for_object_recovery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_test_request_headers(&mut stream);
            let body = "<Error><Code>NoSuchUpload</Code></Error>";
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let response = Client::new()
            .put(format!("http://{address}/object/part"))
            .send()
            .unwrap();
        let error = ensure_storage_success(response, i64::MAX).unwrap_err();
        assert!(matches!(error, UploadError::ExpiredUploadUrl));
        assert!(error.is_retryable());
        server.join().unwrap();
    }

    #[test]
    fn expired_multipart_id_restarts_only_the_unconfirmed_object_before_its_deadline() {
        use std::collections::BTreeMap;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let completed_object = Uuid::new_v4();
        let pending_object = Uuid::new_v4();
        let completed_media = b"already-confirmed".to_vec();
        let pending_media = vec![9_u8; PART_BYTES as usize + 1];
        let pending_sha256 = hex::encode(Sha256::digest(&pending_media));
        let pending_size = pending_media.len() as u64;
        let pending_receipt = EvidenceReceipt {
            object_id: pending_object,
            state: EvidenceState::Verified,
            size_bytes: pending_size,
            sha256: pending_sha256.clone(),
            integrity_verification:
                proctoring_contracts::EvidenceIntegrityVerification::multipart_part_md5_etag(
                    "recovered-parts-2",
                ),
            verified_at: Some(1),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        };
        let pending_receipt_json = serde_json::to_string(&pending_receipt).unwrap();
        let requests_seen = Arc::new(Mutex::new(Vec::new()));
        let requests_for_server = Arc::clone(&requests_seen);
        let server = thread::spawn(move || {
            let mut registration_count = 0;
            let mut start_count = 0;
            let mut new_id_parts = BTreeMap::new();
            let mut old_id_puts = 0;
            let mut new_id_puts = 0;

            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let (headers, mut body, content_length) = read_test_request_headers(&mut stream);
                let request_line = headers.lines().next().unwrap_or_default().to_owned();
                requests_for_server
                    .lock()
                    .unwrap()
                    .push(request_line.clone());
                body = read_test_body(&mut stream, body, content_length);

                if request_line.starts_with("POST ") && request_line.ends_with("/evidence HTTP/1.1")
                {
                    registration_count += 1;
                    let registration: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(registration["object_id"], pending_object.to_string());
                    let response = format!(
                        "{{\"object_id\":\"{pending_object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/unused\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    );
                    write_json_test_response(&mut stream, &response);
                } else if request_line.starts_with("POST ")
                    && request_line.ends_with("/multipart HTTP/1.1")
                {
                    start_count += 1;
                    if start_count == 2 {
                        let response = r#"{"code":"unavailable","message":"provider upload expired; retry with a replacement ID"}"#;
                        write!(
                            stream,
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            response.len(),
                            response
                        )
                        .unwrap();
                    } else {
                        let response =
                            multipart_test_status(pending_object, "active", &BTreeMap::new());
                        write_json_test_response(&mut stream, &response);
                    }
                } else if request_line.starts_with("GET ")
                    && request_line.ends_with("/multipart HTTP/1.1")
                {
                    let response =
                        multipart_test_status(pending_object, "active", &BTreeMap::new());
                    write_json_test_response(&mut stream, &response);
                } else if request_line.ends_with("/multipart/parts HTTP/1.1") {
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let part_number = request["part_number"].as_i64().unwrap() as i32;
                    let size_bytes = if part_number == 1 {
                        PART_BYTES as i64
                    } else {
                        (pending_size - PART_BYTES) as i64
                    };
                    let target = if start_count == 1 {
                        format!("http://{address}/put/expired")
                    } else {
                        format!("http://{address}/put/replacement/{part_number}")
                    };
                    let response = format!(
                        "{{\"object_id\":\"{pending_object}\",\"part_number\":{part_number},\"size_bytes\":{size_bytes},\"upload_url\":\"{target}\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    );
                    write_json_test_response(&mut stream, &response);
                } else if request_line.starts_with("PUT /put/expired ") {
                    old_id_puts += 1;
                    assert_eq!(body.len(), PART_BYTES as usize);
                    let error = "<Error><Code>NoSuchUpload</Code></Error>";
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        error.len(),
                        error
                    )
                    .unwrap();
                } else if request_line.starts_with("PUT /put/replacement/") {
                    let part_number = request_line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|path| path.rsplit('/').next())
                        .and_then(|value| value.parse::<i32>().ok())
                        .unwrap();
                    new_id_puts += 1;
                    let etag = hex::encode(Md5::digest(&body));
                    new_id_parts.insert(part_number, (body.len() as i64, etag));
                    write_storage_test_response(&mut stream);
                } else if request_line.ends_with("/multipart/complete HTTP/1.1") {
                    assert_eq!(new_id_parts.len(), 2);
                    write_json_test_response(&mut stream, &pending_receipt_json);
                    break;
                } else {
                    panic!("unexpected multipart recovery fixture request: {request_line}");
                }
            }

            assert_eq!(registration_count, 3);
            assert_eq!(start_count, 3);
            assert_eq!(old_id_puts, 1);
            assert_eq!(new_id_puts, 2);
        });

        let dir =
            std::env::temp_dir().join(format!("proctoring-expired-multipart-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        journal
            .finalize_segment(
                session,
                completed_object,
                "display:1",
                0,
                1,
                1001,
                "application/octet-stream",
                Cursor::new(completed_media.clone()),
            )
            .unwrap();
        let completed_receipt = EvidenceReceipt {
            object_id: completed_object,
            state: EvidenceState::Verified,
            size_bytes: completed_media.len() as u64,
            sha256: hex::encode(Sha256::digest(&completed_media)),
            integrity_verification:
                proctoring_contracts::EvidenceIntegrityVerification::direct_provider_sha256(
                    "already-uploaded",
                ),
            verified_at: Some(1),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        };
        journal.confirm_upload(&completed_receipt).unwrap();
        let pending_segment = journal
            .finalize_segment(
                session,
                pending_object,
                "display:1",
                1,
                1002,
                2002,
                "application/octet-stream",
                Cursor::new(pending_media),
            )
            .unwrap();

        let ready = journal.ready_uploads(session, 10).unwrap();
        assert_eq!(
            ready
                .iter()
                .map(|segment| segment.registration.object_id)
                .collect::<Vec<_>>(),
            vec![pending_object],
            "a confirmed evidence object is not queued for retransmission"
        );

        let journal = Mutex::new(journal);
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(5);
        config.operation_timeout = Duration::from_secs(30);
        config.max_attempts = 3;
        let receipt =
            upload_with_retries(&pending_segment, "session-token", &config, None).unwrap();
        journal.lock().unwrap().confirm_upload(&receipt).unwrap();
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upload_limiter_caps_concurrent_callers_at_two() {
        let limiter = Arc::new(UploadLimiter::new());
        let barrier = Arc::new(Barrier::new(9));
        let active = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let workers = (0..8)
            .map(|_| {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                let active = Arc::clone(&active);
                let high_water = Arc::clone(&high_water);
                thread::spawn(move || {
                    barrier.wait();
                    let _permit = limiter.acquire();
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    high_water.fetch_max(current, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(20));
                    active.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(high_water.load(Ordering::SeqCst), GLOBAL_UPLOAD_SLOTS);
    }

    #[test]
    fn local_segment_integrity_is_checked_before_upload() {
        let dir = std::env::temp_dir().join(format!("proctoring-integrity-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("segment.webm");
        let original = b"original evidence";
        std::fs::write(&path, original).unwrap();
        let segment = FinalizedSegment {
            session_id: Uuid::new_v4(),
            registration: proctoring_contracts::EvidenceRegistration {
                object_id: Uuid::new_v4(),
                source_id: "display:1".into(),
                segment_index: 0,
                started_at_ms: 0,
                ended_at_ms: 30_000,
                size_bytes: original.len() as u64,
                content_type: "video/webm".into(),
                media_profile: None,
                sha256: hex::encode(Sha256::digest(original)),
                content_md5: String::new(),
            },
            path: path.clone(),
        };
        verify_local_segment(&segment).unwrap();

        std::fs::write(&path, b"short").unwrap();
        assert!(matches!(
            verify_local_segment(&segment),
            Err(UploadError::Protocol(message)) if message.contains("size")
        ));

        std::fs::write(&path, b"tampered evidence").unwrap();
        assert!(matches!(
            verify_local_segment(&segment),
            Err(UploadError::Protocol(message)) if message.contains("checksum")
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn panicked_upload_worker_is_released_and_does_not_hide_sibling_result() {
        let dir = std::env::temp_dir().join(format!("proctoring-upload-panic-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Uuid::new_v4();
        let failed_id = Uuid::new_v4();
        let sibling_id = Uuid::new_v4();
        let mut local_journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        local_journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        for (object_id, source_id) in [(failed_id, "camera:0"), (sibling_id, "display:0")] {
            local_journal
                .finalize_segment(
                    session,
                    object_id,
                    source_id,
                    0,
                    1_000,
                    2_000,
                    "application/octet-stream",
                    std::io::Cursor::new(b"evidence"),
                )
                .unwrap();
            local_journal.mark_upload_started(object_id).unwrap();
        }
        let journal = Mutex::new(local_journal);

        let (failed, sibling) = thread::scope(|scope| {
            let panicked = scope.spawn(|| {
                let _guard = journal.lock().unwrap();
                panic!("simulated upload worker panic while holding journal")
            });
            let succeeded = scope.spawn(|| Ok((sibling_id, None, false)));
            (
                join_transfer_worker(&journal, failed_id, panicked.join()).unwrap(),
                join_transfer_worker(&journal, sibling_id, succeeded.join()).unwrap(),
            )
        });

        assert_eq!(failed.0, failed_id);
        assert_eq!(failed.1.as_deref(), Some("upload worker panicked"));
        assert_eq!(failed.2, false);
        assert_eq!(sibling, (sibling_id, None, false));
        let guard = journal.lock().unwrap();
        let (state, error): (String, Option<String>) = guard
            .db
            .query_row(
                "SELECT state,last_error FROM local_segments WHERE object_id=?1",
                [failed_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "finalized");
        assert_eq!(error.as_deref(), Some("upload worker panicked"));
        drop(guard);
        std::fs::remove_dir_all(dir).unwrap();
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
    fn multipart_status_rejects_duplicate_or_malformed_part_receipts() {
        let object_id = Uuid::new_v4();
        let status = |parts| MultipartStatus {
            object_id,
            state: "active".into(),
            part_size_bytes: PART_BYTES as i64,
            expected_parts: 2,
            parts,
        };
        let part = |part_number, size_bytes| MultipartPart {
            part_number,
            size_bytes,
            etag: "etag".into(),
        };
        let size = PART_BYTES + 1;

        assert!(
            validate_multipart_status(
                &status(vec![part(1, PART_BYTES as i64), part(2, 1)]),
                object_id,
                size,
            )
            .is_ok()
        );
        assert!(matches!(
            validate_multipart_status(
                &status(vec![part(1, PART_BYTES as i64), part(1, PART_BYTES as i64)]),
                object_id,
                size,
            ),
            Err(UploadError::Protocol(message)) if message.contains("duplicate")
        ));
        assert!(matches!(
            validate_multipart_status(&status(vec![part(2, PART_BYTES as i64)]), object_id, size),
            Err(UploadError::Protocol(message)) if message.contains("incorrectly sized")
        ));
        assert!(matches!(
            validate_multipart_status(&status(vec![part(3, 1)]), object_id, size),
            Err(UploadError::Protocol(message)) if message.contains("unexpected part number")
        ));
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
    fn scheduled_upload_recovers_after_storage_refusal_and_reports_live_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = include_bytes!("../../contracts/tests/fixtures/fmp4-video.mp4");
        let sha256 = hex::encode(Sha256::digest(&media));
        let expected_md5 = STANDARD.encode(Md5::digest(&media));
        let expected_sha256 = sha256.clone();
        let media_size = media.len();
        let (tx, rx) = mpsc::channel();
        let (put_tx, put_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for step in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default().to_owned();
                let authorization = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or_default()
                    .to_owned();
                if step == 0 || step == 2 {
                    let body = request.split_once("\r\n\r\n").unwrap().1;
                    let metadata: EvidenceRegistration = serde_json::from_str(body).unwrap();
                    assert_eq!(
                        metadata.media_profile.as_deref(),
                        Some(proctoring_contracts::fmp4::PROFILE)
                    );
                    assert_eq!(metadata.sha256, expected_sha256);
                    assert_eq!(metadata.size_bytes, media_size as u64);
                }
                let response = match step {
                    0 | 2 => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/put\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    ),
                    1 => "<error>private-provider-details</error>".into(),
                    3 => String::new(),
                    _ => format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"verified\",\"size_bytes\":{media_size},\"sha256\":\"{expected_sha256}\",\"integrity_verification\":{{\"object_size\":\"provider_verified\",\"storage_checksum\":{{\"method\":\"provider_sha256_full_object\",\"value\":\"{expected_sha256}\"}},\"whole_object_sha256\":\"provider_verified\"}},\"verified_at\":1,\"media_validation_status\":\"pending\",\"review_status\":\"pending\"}}"
                    ),
                };
                let (status, content_type) = if matches!(step, 0 | 2 | 4) {
                    ("200 OK", "application/json")
                } else if step == 1 {
                    ("403 Forbidden", "application/xml")
                } else {
                    ("200 OK", "application/octet-stream")
                };
                if step == 3 {
                    put_tx.send(()).unwrap();
                    continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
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
                1,
                1001,
                "video/mp4",
                &media[..],
            )
            .unwrap();
        assert_eq!(segment.registration.content_md5, expected_md5);
        let journal = Mutex::new(journal);
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 1;
        let progress = UploadProgress::default();
        config.progress = Some(progress.clone());
        let blocked = upload_next_ready(&journal, session, "session-token", &config)
            .unwrap()
            .unwrap();
        assert_eq!(blocked.retryable_failed, vec![object]);
        assert!(
            blocked.failed[0]
                .1
                .contains("evidence storage returned HTTP 403")
        );
        assert!(!blocked.failed[0].1.contains("private-provider-details"));
        assert!(segment.path.exists());
        assert_eq!(progress.snapshot(session).active_segments, 0);
        assert!(
            upload_next_ready(&journal, session, "session-token", &config)
                .unwrap()
                .is_none()
        );
        journal
            .lock()
            .unwrap()
            .retry_session_uploads(session)
            .unwrap();

        thread::scope(|scope| {
            let work = scope.spawn(|| {
                upload_next_ready(&journal, session, "session-token", &config)
                    .unwrap()
                    .unwrap()
            });
            put_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(550));
            let transferring = progress.snapshot(session);
            let unrelated = progress.snapshot(Uuid::new_v4());
            continue_tx.send(()).unwrap();
            assert_eq!(transferring.transferred_bytes, media_size as u64);
            assert!(transferring.bytes_per_second > 0);
            assert_eq!(unrelated.active_segments, 0);
            assert_eq!(work.join().unwrap().confirmed, vec![object]);
        });
        assert_eq!(progress.snapshot(session).active_segments, 0);
        let journal = journal.lock().unwrap();
        assert_eq!(journal.segment_receipt(object).unwrap().state, "confirmed");
        assert_eq!(
            journal.local_sessions().unwrap()[0].status,
            "admitted",
            "transfer must not seal the recording"
        );
        assert!(
            segment.path.exists(),
            "confirmation alone must not remove local media"
        );
        assert_eq!(segment.registration.sha256, sha256);
        let requests: Vec<_> = rx.try_iter().collect();
        server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[0].0.starts_with("POST /v1/sessions/"));
        assert!(requests[1].0.starts_with("PUT /put "));
        assert!(requests[4].0.contains("/complete "));
        assert_eq!(requests[0].1, "authorization: Bearer session-token");
        assert!(requests[1].1.is_empty());
        assert_eq!(requests[4].1, "authorization: Bearer session-token");
        assert!(requests[3].1.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_direct_upload_url_is_reregistered_within_bounded_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = b"evidence survives a stale upload URL".to_vec();
        let sha256 = hex::encode(Sha256::digest(&media));
        let expected_sha256 = sha256.clone();
        let media_size = media.len();
        let expected_object = object;
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for step in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let line = request.lines().next().unwrap_or_default().to_owned();
                let response = match step {
                    0 => format!(
                        "{{\"object_id\":\"{expected_object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/stale\",\"expires_at\":1,\"required_headers\":{{}}}}"
                    ),
                    1 => {
                        let expires_at = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs()
                            + 300;
                        format!(
                            "{{\"object_id\":\"{expected_object}\",\"state\":\"uploading\",\"upload_url\":\"http://{address}/put\",\"expires_at\":{expires_at},\"required_headers\":{{}}}}"
                        )
                    }
                    2 => String::new(),
                    _ => format!(
                        "{{\"object_id\":\"{expected_object}\",\"state\":\"verified\",\"size_bytes\":{media_size},\"sha256\":\"{expected_sha256}\",\"integrity_verification\":{{\"object_size\":\"provider_verified\",\"storage_checksum\":{{\"method\":\"provider_sha256_full_object\",\"value\":\"{expected_sha256}\"}},\"whole_object_sha256\":\"provider_verified\"}},\"verified_at\":1,\"media_validation_status\":\"pending\",\"review_status\":\"pending\"}}"
                    ),
                };
                let (content_type, content) = if step == 2 {
                    ("application/octet-stream", response.as_bytes())
                } else {
                    ("application/json", response.as_bytes())
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    content.len()
                )
                .unwrap();
                stream.write_all(content).unwrap();
                requests.push(line);
            }
            requests
        });

        let dir = std::env::temp_dir().join(format!("proctoring-expired-url-{}", Uuid::new_v4()));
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
                media_profile: None,
                sha256: sha256.clone(),
                content_md5: STANDARD.encode(Md5::digest(&media)),
            },
            path,
        };
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(2);
        config.operation_timeout = Duration::from_secs(5);
        config.max_attempts = 2;
        let receipt = upload_with_retries(&segment, "session-token", &config, None).unwrap();
        assert_eq!(receipt.object_id, object);
        assert_eq!(receipt.sha256, sha256);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("POST /v1/sessions/"));
        assert!(requests[1].starts_with("POST /v1/sessions/"));
        assert!(requests[2].starts_with("PUT /put "));
        assert!(requests[3].contains("/complete "));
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
                "application/octet-stream",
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
        let deferred = upload_pending_batch(&recovered, session, "session-token", &config).unwrap();
        assert!(deferred.confirmed.is_empty() && deferred.failed.is_empty());
        // Advance the persisted retry schedule without sleeping in the test.
        recovered
            .lock()
            .unwrap()
            .db
            .execute(
                "UPDATE local_segments SET upload_retry_at=unixepoch()-1 WHERE object_id=?1",
                [object.to_string()],
            )
            .unwrap();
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
    fn interrupted_multipart_completion_is_recovered_from_completed_upload_state() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = vec![7_u8; PART_BYTES as usize + 1];
        let sha256 = hex::encode(Sha256::digest(&media));
        let size = media.len() as u64;
        let integrity =
            proctoring_contracts::EvidenceIntegrityVerification::multipart_part_md5_etag("aabb-2");
        let receipt = proctoring_contracts::EvidenceReceipt {
            object_id: object,
            state: EvidenceState::Verified,
            size_bytes: size,
            sha256: sha256.clone(),
            integrity_verification: integrity,
            verified_at: Some(1),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        };
        let receipt_json = serde_json::to_string(&receipt).unwrap();
        let server = thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_test_request(&mut stream);
                let line = request.lines().next().unwrap_or_default();
                let body = if step == 0 {
                    assert!(line.ends_with("/multipart HTTP/1.1"));
                    format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"completed\",\"part_size_bytes\":{PART_BYTES},\"expected_parts\":2,\"parts\":[]}}"
                    )
                } else {
                    assert!(line.ends_with("/multipart/complete HTTP/1.1"));
                    receipt_json.clone()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });

        let dir =
            std::env::temp_dir().join(format!("proctoring-multipart-recovery-{}", Uuid::new_v4()));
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
                1,
                1001,
                "application/octet-stream",
                std::io::Cursor::new(media),
            )
            .unwrap();
        let client = Client::builder().build().unwrap();
        let config = UploadConfig::new(format!("http://{address}/v1"));

        let recovered = upload_multipart(
            &client,
            &segment,
            "session-token",
            &config,
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .unwrap();
        assert_eq!(recovered.object_id, object);
        assert_eq!(recovered.sha256, sha256);
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn multipart_uploader_resumes_interrupted_parts_and_lost_completion_without_duplicates() {
        use std::collections::BTreeMap;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let media = vec![7_u8; PART_BYTES as usize + 1];
        let sha256 = hex::encode(Sha256::digest(&media));
        let media_size = media.len() as u64;
        let receipt = EvidenceReceipt {
            object_id: object,
            state: EvidenceState::Verified,
            size_bytes: media_size,
            sha256: sha256.clone(),
            integrity_verification:
                proctoring_contracts::EvidenceIntegrityVerification::multipart_part_md5_etag(
                    "part-md5-composite-2",
                ),
            verified_at: Some(1),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        };
        let receipt_json = serde_json::to_string(&receipt).unwrap();
        let server = thread::spawn(move || {
            let mut stored_parts: BTreeMap<i32, (i64, String)> = BTreeMap::new();
            let mut put_attempts = HashMap::<i32, usize>::new();
            let mut multipart_starts = 0;
            let mut completion_requests = 0;
            let mut committed_objects = 0;
            let mut partial_put_body_bytes = None;
            let mut remote_completed = false;

            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let (headers, mut body_bytes, content_length) =
                    read_test_request_headers(&mut stream);
                let first_line = headers.lines().next().unwrap_or_default().to_owned();

                if first_line.starts_with("PUT /put/1 ")
                    && put_attempts.get(&1).copied().unwrap_or_default() == 0
                {
                    put_attempts.insert(1, 1);
                    body_bytes =
                        read_test_body_until(&mut stream, body_bytes, content_length, 64 * 1024);
                    assert!(body_bytes.len() > 0 && body_bytes.len() < content_length);
                    partial_put_body_bytes = Some((body_bytes.len(), content_length));
                    // Drop the connection before the complete first part arrives.
                    continue;
                }

                body_bytes = read_test_body(&mut stream, body_bytes, content_length);
                let body = String::from_utf8_lossy(&body_bytes);

                if first_line.starts_with("POST ") && first_line.ends_with("/evidence HTTP/1.1") {
                    let response = format!(
                        "{{\"object_id\":\"{object}\",\"state\":\"uploading\",\"required_headers\":{{}}}}"
                    );
                    write_json_test_response(&mut stream, &response);
                } else if first_line.starts_with("POST ")
                    && first_line.ends_with("/multipart HTTP/1.1")
                {
                    multipart_starts += 1;
                    let state = if remote_completed {
                        "completed"
                    } else {
                        "active"
                    };
                    let response = multipart_test_status(object, state, &stored_parts);
                    write_json_test_response(&mut stream, &response);
                } else if first_line.starts_with("GET ")
                    && first_line.ends_with("/multipart HTTP/1.1")
                {
                    let response = multipart_test_status(object, "active", &stored_parts);
                    write_json_test_response(&mut stream, &response);
                } else if first_line.ends_with("/multipart/parts HTTP/1.1") {
                    let request_json: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let part_number = request_json["part_number"].as_i64().unwrap() as i32;
                    let size_bytes = if part_number == 1 {
                        PART_BYTES as i64
                    } else {
                        (media_size - PART_BYTES) as i64
                    };
                    let response = format!(
                        "{{\"object_id\":\"{object}\",\"part_number\":{part_number},\"size_bytes\":{size_bytes},\"upload_url\":\"http://{address}/put/{part_number}\",\"expires_at\":9999999999,\"required_headers\":{{}}}}"
                    );
                    write_json_test_response(&mut stream, &response);
                } else if first_line.starts_with("PUT /put/1 ") {
                    let attempt = put_attempts.entry(1).or_default();
                    *attempt += 1;
                    assert_eq!(*attempt, 2);
                    assert_eq!(body_bytes.len(), PART_BYTES as usize);
                    let etag = hex::encode(Md5::digest(&body_bytes));
                    stored_parts.insert(1, (body_bytes.len() as i64, etag));
                    write_storage_test_response(&mut stream);
                } else if first_line.starts_with("PUT /put/2 ") {
                    let attempt = put_attempts.entry(2).or_default();
                    *attempt += 1;
                    assert_eq!(*attempt, 1);
                    assert_eq!(body_bytes.len(), (media_size - PART_BYTES) as usize);
                    let etag = hex::encode(Md5::digest(&body_bytes));
                    stored_parts.insert(2, (body_bytes.len() as i64, etag));
                    // Model storage persisting the full part while its success response is lost.
                } else if first_line.ends_with("/multipart/complete HTTP/1.1") {
                    completion_requests += 1;
                    assert_eq!(stored_parts.len(), 2);
                    if !remote_completed {
                        remote_completed = true;
                        committed_objects += 1;
                        // The server has one durable object, but the response is interrupted.
                    } else {
                        write_json_test_response(&mut stream, &receipt_json);
                        break;
                    }
                } else {
                    panic!("unexpected multipart fixture request: {first_line}");
                }
                // Connections dropped without a response simulate lost/partial transfers.
            }

            assert_eq!(multipart_starts, 4);
            assert_eq!(put_attempts.get(&1), Some(&2));
            assert_eq!(put_attempts.get(&2), Some(&1));
            assert_eq!(completion_requests, 2);
            assert_eq!(committed_objects, 1);
            assert!(stored_parts.contains_key(&1) && stored_parts.contains_key(&2));
            partial_put_body_bytes.expect("the initial part PUT was interrupted");
        });

        let dir =
            std::env::temp_dir().join(format!("proctoring-multipart-resume-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut journal =
            Journal::open_with_media_root(dir.join("journal.sqlite"), dir.join("media")).unwrap();
        journal
            .admit(session, 2_000_000_000, 2_100_000_000)
            .unwrap();
        journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1,
                1001,
                "application/octet-stream",
                std::io::Cursor::new(media),
            )
            .unwrap();
        let journal = Mutex::new(journal);
        let mut config = UploadConfig::new(format!("http://{address}/v1"));
        config.request_timeout = Duration::from_secs(5);
        config.operation_timeout = Duration::from_secs(20);
        config.max_attempts = 1;

        let interrupted_put =
            upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert!(interrupted_put.confirmed.is_empty());
        assert_eq!(interrupted_put.failed.len(), 1);
        assert_eq!(interrupted_put.retryable_failed, vec![object]);
        retry_segment_now(&journal, object);

        let lost_part_response =
            upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert!(lost_part_response.confirmed.is_empty());
        assert_eq!(lost_part_response.failed.len(), 1);
        assert_eq!(lost_part_response.retryable_failed, vec![object]);
        retry_segment_now(&journal, object);

        let lost_completion_response =
            upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert!(lost_completion_response.confirmed.is_empty());
        assert_eq!(lost_completion_response.failed.len(), 1);
        assert_eq!(lost_completion_response.retryable_failed, vec![object]);
        retry_segment_now(&journal, object);

        let resumed = upload_pending_batch(&journal, session, "session-token", &config).unwrap();
        assert_eq!(resumed.confirmed, vec![object]);
        assert!(resumed.failed.is_empty());
        let guard = journal.lock().unwrap();
        assert_eq!(guard.segment_receipt(object).unwrap().state, "confirmed");
        assert_eq!(guard.pending_uploads(session).unwrap().len(), 0);
        drop(guard);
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
                "application/octet-stream",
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

    fn read_test_request_headers(stream: &mut TcpStream) -> (String, Vec<u8>, usize) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = stream.read(&mut chunk).unwrap();
            assert_ne!(read, 0, "client closed before sending HTTP headers");
            bytes.extend_from_slice(&chunk[..read]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let body = bytes[header_end + 4..].to_vec();
            return (headers, body, content_length);
        }
    }

    fn read_test_body_until(
        stream: &mut TcpStream,
        mut body: Vec<u8>,
        expected: usize,
        minimum: usize,
    ) -> Vec<u8> {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut chunk = [0_u8; 4096];
        while body.len() < minimum && body.len() < expected {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body
    }

    fn read_test_body(stream: &mut TcpStream, mut body: Vec<u8>, expected: usize) -> Vec<u8> {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut chunk = [0_u8; 64 * 1024];
        while body.len() < expected {
            let read = stream.read(&mut chunk).unwrap();
            assert_ne!(
                read, 0,
                "client closed before the complete HTTP body arrived"
            );
            body.extend_from_slice(&chunk[..read]);
        }
        assert_eq!(body.len(), expected);
        body
    }

    fn multipart_test_status(
        object: Uuid,
        state: &str,
        parts: &std::collections::BTreeMap<i32, (i64, String)>,
    ) -> String {
        let parts = parts
            .iter()
            .map(|(number, (size, etag))| {
                format!("{{\"part_number\":{number},\"size_bytes\":{size},\"etag\":\"{etag}\"}}")
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"object_id\":\"{object}\",\"state\":\"{state}\",\"part_size_bytes\":{PART_BYTES},\"expected_parts\":2,\"parts\":[{parts}]}}"
        )
    }

    fn write_json_test_response(stream: &mut TcpStream, body: &str) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    }

    fn write_storage_test_response(stream: &mut TcpStream) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    }

    fn retry_segment_now(journal: &Mutex<Journal>, object: Uuid) {
        journal
            .lock()
            .unwrap()
            .db
            .execute(
                "UPDATE local_segments SET upload_retry_at=unixepoch()-1 WHERE object_id=?1",
                [object.to_string()],
            )
            .unwrap();
    }
}
