//! Deterministic capture input for explicit CI builds. This is not a native
//! capture backend and emits tiny typed source samples, never user media.

use crate::capture::{
    CaptureBackend, CaptureError, CaptureEvent, CapturedFrame, CoverageEvent, SourceDescriptor,
    SourceKind,
};
use proctoring_client_core::{
    upload::{complete_session, UploadConfig},
    Journal,
};
use proctoring_contracts::{
    CoverageRange, CoverageState, EventBatch, EvidenceCompletionRequest, EvidenceRegistration,
    SessionManifestReceipt, SessionManifestRequest,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::Mutex,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SESSION_ORIGIN_MS: i64 = 1_000;
const MAX_VIRTUAL_RECORDS: u64 = 50_000;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VirtualSourceData {
    Display {
        frame: CapturedFrame,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Camera {
        frame: CapturedFrame,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Microphone {
        frame: CapturedFrame,
        sample_rate_hz: u32,
        channels: u16,
        pcm_i16: Vec<i16>,
    },
    SystemAudio {
        frame: CapturedFrame,
        sample_rate_hz: u32,
        channels: u16,
        pcm_i16: Vec<i16>,
    },
}

impl VirtualSourceData {
    fn frame(&self) -> &CapturedFrame {
        match self {
            Self::Display { frame, .. }
            | Self::Camera { frame, .. }
            | Self::Microphone { frame, .. }
            | Self::SystemAudio { frame, .. } => frame,
        }
    }
    fn source_kind(&self) -> &'static str {
        match self {
            Self::Display { .. } => "display",
            Self::Camera { .. } => "camera",
            Self::Microphone { .. } => "microphone",
            Self::SystemAudio { .. } => "system_audio",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum VirtualEvent {
    Coverage { event: CoverageEvent },
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "recordType", rename_all = "camelCase")]
pub enum VirtualRecord {
    SourceData {
        data: VirtualSourceData,
    },
    Event {
        timestamp_ns: u64,
        event: VirtualEvent,
    },
}

#[derive(Default)]
pub struct VirtualCaptureBackend {
    sources: Vec<SourceDescriptor>,
    records: Vec<VirtualRecord>,
    cursor: usize,
    running: bool,
    duration_seconds: u64,
    interval_seconds: u64,
}

impl CaptureBackend for VirtualCaptureBackend {
    fn enumerate_sources(&mut self) -> Result<Vec<SourceDescriptor>, CaptureError> {
        self.sources = virtual_sources();
        Ok(self.sources.clone())
    }

    fn start(
        &mut self,
        source_ids: &[String],
        _common_clock_origin_ns: u64,
    ) -> Result<(), CaptureError> {
        let sources = if self.sources.is_empty() {
            virtual_sources()
        } else {
            self.sources.clone()
        };
        if source_ids
            .iter()
            .any(|id| !sources.iter().any(|source| &source.id == id))
        {
            return Err(CaptureError::Backend("unknown virtual source id".into()));
        }
        self.sources = sources
            .into_iter()
            .filter(|source| source_ids.contains(&source.id))
            .collect();
        let duration = if self.duration_seconds == 0 {
            10
        } else {
            self.duration_seconds
        };
        let interval = if self.interval_seconds == 0 {
            30
        } else {
            self.interval_seconds
        };
        self.records = fixture_records(&self.sources, duration, interval);
        self.cursor = 0;
        self.running = true;
        Ok(())
    }

    fn next_event(&mut self) -> Result<Option<CaptureEvent>, CaptureError> {
        Ok(self.next_record().map(record_into_capture_event))
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        self.running = false;
        Ok(())
    }
}

impl VirtualCaptureBackend {
    pub fn configure_timing(
        &mut self,
        duration_seconds: u64,
        interval_seconds: u64,
    ) -> Result<(), CaptureError> {
        if duration_seconds == 0 || interval_seconds == 0 {
            return Err(CaptureError::Backend(
                "duration and interval must be positive".into(),
            ));
        }
        let samples = duration_seconds
            .checked_add(interval_seconds - 1)
            .ok_or_else(|| CaptureError::Backend("duration overflow".into()))?
            / interval_seconds;
        let record_count = samples
            .checked_mul(7)
            .and_then(|count| count.checked_add(9))
            .ok_or_else(|| CaptureError::Backend("virtual record count overflow".into()))?;
        if record_count > MAX_VIRTUAL_RECORDS || usize::try_from(interval_seconds).is_err() {
            return Err(CaptureError::Backend(
                "virtual fixture exceeds its bounded record budget".into(),
            ));
        }
        self.duration_seconds = duration_seconds;
        self.interval_seconds = interval_seconds;
        Ok(())
    }

    pub fn next_record(&mut self) -> Option<VirtualRecord> {
        if !self.running {
            return None;
        }
        let record = self.records.get(self.cursor).cloned();
        self.cursor += usize::from(record.is_some());
        record
    }
}

fn record_into_capture_event(record: VirtualRecord) -> CaptureEvent {
    match record {
        VirtualRecord::SourceData { data } => match data {
            VirtualSourceData::Display {
                frame,
                width,
                height,
                rgba,
            }
            | VirtualSourceData::Camera {
                frame,
                width,
                height,
                rgba,
            } => CaptureEvent::VideoFrame {
                frame,
                width,
                height,
                rgba,
            },
            VirtualSourceData::Microphone {
                frame,
                sample_rate_hz,
                channels,
                pcm_i16,
            }
            | VirtualSourceData::SystemAudio {
                frame,
                sample_rate_hz,
                channels,
                pcm_i16,
            } => CaptureEvent::AudioSamples {
                timestamp_ns: frame.timestamp_ns,
                source_id: frame.source_id,
                sample_rate_hz,
                channels,
                pcm_i16,
            },
        },
        VirtualRecord::Event {
            event: VirtualEvent::Coverage { event },
            ..
        } => CaptureEvent::Coverage(event),
    }
}

fn capture_event_into_record(event: CaptureEvent) -> VirtualRecord {
    match event {
        CaptureEvent::VideoFrame {
            frame,
            width,
            height,
            rgba,
        } => {
            let data = if frame.source_id.starts_with("camera:") {
                VirtualSourceData::Camera {
                    frame,
                    width,
                    height,
                    rgba,
                }
            } else {
                VirtualSourceData::Display {
                    frame,
                    width,
                    height,
                    rgba,
                }
            };
            VirtualRecord::SourceData { data }
        }
        CaptureEvent::AudioSamples {
            timestamp_ns,
            source_id,
            sample_rate_hz,
            channels,
            pcm_i16,
        } => {
            let frame = CapturedFrame {
                timestamp_ns,
                source_id: source_id.clone(),
                payload: pcm_i16
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect(),
            };
            let data = if source_id.starts_with("microphone:") {
                VirtualSourceData::Microphone {
                    frame,
                    sample_rate_hz,
                    channels,
                    pcm_i16,
                }
            } else {
                VirtualSourceData::SystemAudio {
                    frame,
                    sample_rate_hz,
                    channels,
                    pcm_i16,
                }
            };
            VirtualRecord::SourceData { data }
        }
        CaptureEvent::Coverage(event) => {
            let timestamp_ns = match &event {
                CoverageEvent::SourceStarted { timestamp_ns, .. }
                | CoverageEvent::SourceInterrupted { timestamp_ns, .. }
                | CoverageEvent::SourceRecovered { timestamp_ns, .. }
                | CoverageEvent::SourceUnavailable { timestamp_ns, .. }
                | CoverageEvent::TopologyChanged { timestamp_ns, .. } => *timestamp_ns,
            };
            VirtualRecord::Event {
                timestamp_ns,
                event: VirtualEvent::Coverage { event },
            }
        }
    }
}

fn virtual_sources() -> Vec<SourceDescriptor> {
    let mut sources = (0..4)
        .map(|index| SourceDescriptor {
            id: format!("display:{index}"),
            label: format!("CI display {index}"),
            kind: SourceKind::Display,
        })
        .collect::<Vec<_>>();
    sources.extend([
        SourceDescriptor {
            id: "camera:ci".into(),
            label: "CI camera".into(),
            kind: SourceKind::Camera,
        },
        SourceDescriptor {
            id: "microphone:ci".into(),
            label: "CI microphone".into(),
            kind: SourceKind::Microphone,
        },
        SourceDescriptor {
            id: "system-audio:ci".into(),
            label: "CI system audio".into(),
            kind: SourceKind::SystemAudio,
        },
    ]);
    sources
}

fn fixture_records(
    sources: &[SourceDescriptor],
    duration_seconds: u64,
    interval_seconds: u64,
) -> Vec<VirtualRecord> {
    let mut records = Vec::new();
    let started = sources
        .iter()
        .map(|source| CoverageEvent::SourceStarted {
            source_id: source.id.clone(),
            timestamp_ns: 1_000_000,
        })
        .collect::<Vec<_>>();
    for event in started {
        records.push(VirtualRecord::Event {
            timestamp_ns: 1_000_000,
            event: VirtualEvent::Coverage { event },
        });
    }
    let display_ids = sources
        .iter()
        .filter(|source| source.kind == SourceKind::Display)
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    records.push(VirtualRecord::Event {
        timestamp_ns: 2_000_000,
        event: VirtualEvent::Coverage {
            event: CoverageEvent::TopologyChanged {
                timestamp_ns: 2_000_000,
                source_ids: display_ids,
            },
        },
    });

    for second in (0..duration_seconds).step_by(interval_seconds as usize) {
        for source in sources {
            let timestamp_ns =
                1_000_000 + second * 1_000_000_000 + stable_source_offset(&source.id) * 1_000_000;
            let rgba = vec![
                0x20 + stable_source_offset(&source.id) as u8,
                0x40,
                0x60,
                0xff,
            ]
            .repeat(4);
            let pcm_i16: Vec<i16> = vec![0, 1024, -1024, 0];
            let payload = match source.kind {
                SourceKind::Display | SourceKind::Camera => rgba.clone(),
                SourceKind::Microphone | SourceKind::SystemAudio => {
                    pcm_i16.iter().flat_map(|v| v.to_le_bytes()).collect()
                }
            };
            let frame = CapturedFrame {
                timestamp_ns,
                source_id: source.id.clone(),
                payload,
            };
            let data = match source.kind {
                SourceKind::Display => VirtualSourceData::Display {
                    frame,
                    width: 2,
                    height: 2,
                    rgba,
                },
                SourceKind::Camera => VirtualSourceData::Camera {
                    frame,
                    width: 2,
                    height: 2,
                    rgba,
                },
                SourceKind::Microphone => VirtualSourceData::Microphone {
                    frame,
                    sample_rate_hz: 16_000,
                    channels: 1,
                    pcm_i16: pcm_i16.clone(),
                },
                SourceKind::SystemAudio => VirtualSourceData::SystemAudio {
                    frame,
                    sample_rate_hz: 48_000,
                    channels: 2,
                    pcm_i16,
                },
            };
            records.push(VirtualRecord::SourceData { data });
        }
    }

    if sources.iter().any(|source| source.id == "display:2") {
        let interrupted_ns = duration_seconds * 500_000_000;
        let recovered_ns = interrupted_ns + 250_000_000;
        records.push(VirtualRecord::Event {
            timestamp_ns: interrupted_ns,
            event: VirtualEvent::Coverage {
                event: CoverageEvent::SourceInterrupted {
                    source_id: "display:2".into(),
                    timestamp_ns: interrupted_ns,
                    reason: "deterministic CI interruption".into(),
                },
            },
        });
        records.push(VirtualRecord::Event {
            timestamp_ns: recovered_ns,
            event: VirtualEvent::Coverage {
                event: CoverageEvent::SourceRecovered {
                    source_id: "display:2".into(),
                    timestamp_ns: recovered_ns,
                },
            },
        });
    }
    records.sort_by_key(|record| match record {
        VirtualRecord::SourceData { data } => data.frame().timestamp_ns,
        VirtualRecord::Event { timestamp_ns, .. } => *timestamp_ns,
    });
    records
}

fn stable_source_offset(source: &str) -> u64 {
    source.bytes().fold(0_u64, |acc, byte| {
        acc.wrapping_mul(31).wrapping_add(byte as u64)
    }) % 4
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub struct CiReport {
    pub status: &'static str,
    schema_version: u32,
    qualification_scope: &'static str,
    source_sha: String,
    virtual_data_sha: String,
    duration_seconds: u64,
    segment_interval_seconds: u64,
    session_id: String,
    source_records: Vec<SourceReport>,
    segments: Vec<SegmentReport>,
    receipts: Vec<ReceiptReport>,
    manifest: ManifestReport,
    playback: PlaybackReport,
    coverage_events: Vec<serde_json::Value>,
    injected_failures: Vec<String>,
    stage_status: BTreeMap<String, String>,
}
#[derive(Serialize)]
struct SourceReport {
    source_id: String,
    kind: String,
    started_ns: u64,
    ended_ns: u64,
    status: String,
}
#[derive(Serialize)]
struct SegmentReport {
    object_id: String,
    source_id: String,
    segment_index: u64,
    start_ms: i64,
    end_ms: i64,
    size_bytes: u64,
    sha256: String,
    ftyp_moov_moof_mdat_verified: bool,
    decode_verified: bool,
    media_source: &'static str,
}
#[derive(Serialize)]
struct ReceiptReport {
    object_id: String,
    sha256: String,
    size_bytes: u64,
    confirmed_at: Option<i64>,
    status: String,
}
#[derive(Serialize)]
struct ManifestReport {
    status: String,
    object_ids: Vec<String>,
    sha256: String,
}
#[derive(Serialize)]
struct PlaybackReport {
    status: &'static str,
    seeks: u32,
    gaps: u32,
}

/// Run the real client Journal + upload/manifest path against an ephemeral
/// localhost API fixture. This verifies SQLite and API-fixture behavior only;
/// it does not exercise the media encoder, source-derived segments, or playback.
pub fn run_ci(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
) -> Result<CiReport, String> {
    if duration_seconds == 0 || interval_seconds == 0 {
        return Err("duration and interval must be positive".into());
    }
    if source_scope != "virtualized-ci-only" {
        return Err("source scope must be virtualized-ci-only".into());
    }
    if source_sha.trim().is_empty() {
        return Err("source SHA must not be empty".into());
    }
    let mut backend = VirtualCaptureBackend::default();
    backend
        .configure_timing(duration_seconds, interval_seconds)
        .map_err(|e| format!("configure: {e:?}"))?;
    let sources = backend
        .enumerate_sources()
        .map_err(|e| format!("enumerate: {e:?}"))?;
    let ids = sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    backend
        .start(&ids, 0)
        .map_err(|e| format!("start: {e:?}"))?;
    let mut records = Vec::new();
    loop {
        match backend.next_event().map_err(|e| format!("poll: {e:?}"))? {
            Some(event) => records.push(capture_event_into_record(event)),
            None => break,
        }
    }
    backend.stop().map_err(|e| format!("stop: {e:?}"))?;

    let session_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let root = std::env::temp_dir().join(format!("proctoring-ci-virtual-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let mut journal =
        Journal::open_with_media_root(root.join("journal.sqlite"), root.join("media"))
            .map_err(|e| e.to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    journal
        .admit(session_id, now + 3_600, now + 86_400)
        .map_err(|e| e.to_string())?;

    for record in &records {
        match record {
            VirtualRecord::SourceData { data } => {
                let frame = data.frame();
                let at_ms = SESSION_ORIGIN_MS + (frame.timestamp_ns / 1_000_000) as i64;
                let payload = serde_json::json!({"sourceId":frame.source_id,"sourceKind":data.source_kind(),"timestampNs":frame.timestamp_ns,"payloadBytes":frame.payload.len()});
                let encoded = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
                journal
                    .append_event_next(session_id, "capture.virtual_sample", at_ms, &encoded)
                    .map_err(|e| e.to_string())?;
                journal
                    .record_coverage(
                        session_id,
                        &CoverageRange {
                            source_id: frame.source_id.clone(),
                            started_at_ms: at_ms,
                            ended_at_ms: at_ms + 1,
                            state: CoverageState::Captured,
                        },
                    )
                    .map_err(|e| e.to_string())?;
            }
            VirtualRecord::Event {
                timestamp_ns,
                event,
            } => {
                let at_ms = SESSION_ORIGIN_MS + (*timestamp_ns / 1_000_000) as i64;
                let encoded = serde_json::to_vec(event).map_err(|e| e.to_string())?;
                journal
                    .append_event_next(session_id, "capture.virtual_event", at_ms, &encoded)
                    .map_err(|e| e.to_string())?;
                if let VirtualEvent::Coverage {
                    event:
                        CoverageEvent::SourceInterrupted {
                            source_id,
                            timestamp_ns,
                            ..
                        },
                } = event
                {
                    let start = SESSION_ORIGIN_MS + (*timestamp_ns / 1_000_000) as i64;
                    journal
                        .record_coverage(
                            session_id,
                            &CoverageRange {
                                source_id: source_id.clone(),
                                started_at_ms: start,
                                ended_at_ms: start + 250,
                                state: CoverageState::Gap,
                            },
                        )
                        .map_err(|e| e.to_string())?;
                }
            }
        }
    }
    let coverage_ranges = journal
        .coverage_ranges(session_id)
        .map_err(|e| e.to_string())?;
    let gap_ranges = coverage_ranges
        .iter()
        .filter(|range| range.state == CoverageState::Gap)
        .count();
    let media = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
    let media_validation =
        proctoring_contracts::fmp4::inspect(media, proctoring_contracts::fmp4::TrackKind::Video)
            .map_err(|e| format!("bundled fMP4 fixture failed structural validation: {e}"))?;
    let virtual_data_sha = hex::encode(Sha256::digest(
        serde_json::to_vec(&records).map_err(|e| e.to_string())?,
    ));
    let segment_end_ms = SESSION_ORIGIN_MS + media_validation.duration.milliseconds_ceil() as i64;
    journal
        .finalize_segment(
            session_id,
            object_id,
            "display:0",
            0,
            SESSION_ORIGIN_MS,
            segment_end_ms,
            "video/mp4",
            &media[..],
        )
        .map_err(|e| e.to_string())?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let expected_media = media.to_vec();
    let server =
        thread::spawn(move || fixture_server(listener, session_id, object_id, expected_media));
    let journal = Mutex::new(journal);
    let mut config = UploadConfig::new(format!("http://{address}/v1"));
    config.request_timeout = Duration::from_secs(3);
    config.operation_timeout = Duration::from_secs(15);
    config.max_attempts = 1;
    let completion = complete_session(&journal, session_id, "ci-session-token", &config)
        .map_err(|e| e.to_string())?;
    let local = journal.lock().map_err(|_| "journal lock poisoned")?;
    let persisted_receipt = local
        .confirmed_manifest_receipt(session_id)
        .map_err(|e| e.to_string())?
        .ok_or("local journal did not persist manifest receipt")?;
    let segments = local
        .session_segments(session_id)
        .map_err(|e| e.to_string())?;
    let segment_receipt = local
        .segment_receipt(object_id)
        .map_err(|e| e.to_string())?;
    let source_records = ids
        .iter()
        .map(|source_id| {
            let descriptor = sources
                .iter()
                .find(|source| &source.id == source_id)
                .expect("source descriptor exists");
            let samples = records
                .iter()
                .filter_map(|record| match record {
                    VirtualRecord::SourceData { data } if data.frame().source_id == *source_id => {
                        Some(data.frame().timestamp_ns)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            SourceReport {
                source_id: source_id.clone(),
                kind: match descriptor.kind {
                    SourceKind::Display => "display",
                    SourceKind::Camera => "camera",
                    SourceKind::Microphone => "microphone",
                    SourceKind::SystemAudio => "system_audio",
                }
                .into(),
                started_ns: 1_000_000,
                ended_ns: samples.last().copied().unwrap_or(1_000_000),
                status: if samples.is_empty() {
                    "unavailable"
                } else {
                    "sampled"
                }
                .into(),
            }
        })
        .collect::<Vec<_>>();
    let segment_reports = segments
        .iter()
        .map(|segment| SegmentReport {
            object_id: segment.registration.object_id.to_string(),
            source_id: segment.registration.source_id.clone(),
            segment_index: segment.registration.segment_index,
            start_ms: segment.registration.started_at_ms,
            end_ms: segment.registration.ended_at_ms,
            size_bytes: segment.registration.size_bytes,
            sha256: segment.registration.sha256.clone(),
            ftyp_moov_moof_mdat_verified: true,
            decode_verified: false,
            media_source: "bundled_api_fixture_not_generated_from_virtual_source_samples",
        })
        .collect::<Vec<_>>();
    let receipt_report = ReceiptReport {
        object_id: object_id.to_string(),
        sha256: segments[0].registration.sha256.clone(),
        size_bytes: segments[0].registration.size_bytes,
        confirmed_at: Some(1),
        status: segment_receipt.state,
    };
    let coverage_events = records
        .iter()
        .filter_map(|record| match record {
            VirtualRecord::Event { event, .. } => serde_json::to_value(event).ok(),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut stage_status = BTreeMap::new();
    stage_status.insert("virtual_capture".into(), "complete".into());
    stage_status.insert("journal_sqlite".into(), "complete".into());
    stage_status.insert(
        "fmp4_structural_validation_api_fixture".into(),
        "complete".into(),
    );
    stage_status.insert("evidence_upload_api_fixture".into(), "complete".into());
    stage_status.insert("manifest_api_fixture".into(), "complete".into());
    stage_status.insert("source_derived_media".into(), "blocked".into());
    stage_status.insert("media_decode".into(), "not_attempted".into());
    stage_status.insert("playback_seek".into(), "not_attempted".into());
    stage_status.insert("hardware_capture".into(), "not_attempted".into());
    drop(local);
    let fixture_receipt = server.join().map_err(|_| "CI fixture server panicked")??;
    if completion.manifest_id != fixture_receipt.manifest_id {
        return Err("manifest receipt did not match local fixture server result".into());
    }
    let _ = fs::remove_dir_all(&root);
    Ok(CiReport {
        status: "blocked",
        schema_version: 1,
        qualification_scope: "virtualized-ci-only",
        source_sha: source_sha.to_owned(),
        virtual_data_sha,
        duration_seconds,
        segment_interval_seconds: interval_seconds,
        session_id: session_id.to_string(),
        source_records,
        segments: segment_reports,
        receipts: vec![receipt_report],
        manifest: ManifestReport {
            status: "completed_by_local_api_fixture".into(),
            object_ids: vec![object_id.to_string()],
            sha256: persisted_receipt.manifest_sha256,
        },
        playback: PlaybackReport {
            status: "not_attempted",
            seeks: 0,
            gaps: gap_ranges as u32,
        },
        coverage_events,
        injected_failures: vec!["display:2 interruption and recovery".into()],
        stage_status,
    })
}

fn fixture_server(
    listener: TcpListener,
    session_id: Uuid,
    object_id: Uuid,
    media: Vec<u8>,
) -> Result<SessionManifestReceipt, String> {
    let mut verified_registration: Option<EvidenceRegistration> = None;
    let mut manifest_receipt = None;
    for step in 0..5 {
        let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
        let request = read_request(&mut stream).map_err(|e| e.to_string())?;
        let (line, body) = request;
        let response = match step {
            0 => {
                if !line.starts_with("POST /v1/sessions/") || !line.ends_with("/events HTTP/1.1") {
                    return Err(format!("unexpected event request: {line}"));
                }
                let batch: EventBatch = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                let sequence = batch.events.last().ok_or("empty event batch")?.sequence;
                serde_json::json!({"acknowledged_sequence":sequence})
            }
            1 => {
                if !line.ends_with("/evidence HTTP/1.1") {
                    return Err(format!("unexpected evidence registration: {line}"));
                }
                let registration: EvidenceRegistration =
                    serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                if registration.object_id != object_id {
                    return Err("server rejected unexpected evidence object id".into());
                }
                if registration.size_bytes != media.len() as u64
                    || registration.sha256 != hex::encode(Sha256::digest(&media))
                {
                    return Err("server rejected evidence registration checksum/size".into());
                }
                verified_registration = Some(registration.clone());
                serde_json::json!({"object_id":object_id,"state":"uploading","upload_url":format!("http://{}/put", listener.local_addr().map_err(|e| e.to_string())?),"expires_at":9_999_999_999_i64,"required_headers":{}})
            }
            2 => {
                if !line.starts_with("PUT /put ") || body != media {
                    return Err(
                        "object-store fixture received bytes different from the registered fMP4"
                            .into(),
                    );
                }
                write_response(&mut stream, "application/octet-stream", &[])
                    .map_err(|e| e.to_string())?;
                continue;
            }
            3 => {
                let registration = verified_registration
                    .as_ref()
                    .ok_or("missing evidence registration")?;
                let completion: EvidenceCompletionRequest =
                    serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                if completion.sha256 != registration.sha256 {
                    return Err("completion SHA-256 mismatch".into());
                }
                serde_json::json!({"object_id":object_id,"state":"verified","size_bytes":registration.size_bytes,"sha256":registration.sha256,"integrity_verification":{"object_size":"provider_verified","storage_checksum":{"method":"provider_sha256_full_object","value":registration.sha256},"whole_object_sha256":"provider_verified"},"verified_at":1,"media_validation_status":"pending","review_status":"pending"})
            }
            _ => {
                if !line.ends_with("/manifest/complete HTTP/1.1") {
                    return Err(format!("unexpected manifest request: {line}"));
                }
                let manifest: SessionManifestRequest =
                    serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                if manifest.expected_object_ids != vec![object_id] || manifest.coverage.is_empty() {
                    return Err("manifest did not cover expected object and source ranges".into());
                }
                let hash = manifest_hash(&manifest)?;
                let receipt = SessionManifestReceipt {
                    manifest_id: manifest.manifest_id,
                    object_count: 1,
                    manifest_sha256: hash,
                    capture_status: "complete".into(),
                    storage_status: "complete".into(),
                    media_validation_status: "pending".into(),
                    review_status: "pending".into(),
                    completed_at: 1,
                };
                manifest_receipt = Some(receipt.clone());
                serde_json::to_value(receipt).map_err(|e| e.to_string())?
            }
        };
        let encoded = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        write_response(&mut stream, "application/json", &encoded).map_err(|e| e.to_string())?;
    }
    let receipt = manifest_receipt.ok_or("fixture did not receive manifest")?;
    let _ = session_id;
    Ok(receipt)
}

fn manifest_hash(request: &SessionManifestRequest) -> Result<String, String> {
    let mut ids = request.expected_object_ids.clone();
    ids.sort_unstable();
    let mut coverage = request.coverage.clone();
    coverage.sort_by_key(|r| {
        (
            r.source_id.clone(),
            r.started_at_ms,
            r.ended_at_ms,
            format!("{:?}", r.state),
        )
    });
    let canonical = serde_json::to_vec(&serde_json::json!({"manifest_id":request.manifest_id,"expected_object_ids":ids,"coverage":coverage,"final_event_sequence":request.final_event_sequence})).map_err(|e| e.to_string())?;
    Ok(hex::encode(Sha256::digest(canonical)))
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
        if head.len() > 64 * 1024 {
            return Err(std::io::Error::other("oversized HTTP headers"));
        }
    }
    let header_text = String::from_utf8_lossy(&head);
    let line = header_text.lines().next().unwrap_or_default().to_owned();
    let length = header_text
        .lines()
        .find_map(|h| {
            h.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok((line, body))
}

fn write_response(stream: &mut TcpStream, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    stream.write_all(body)
}

pub fn write_reports(
    report: &CiReport,
    json_path: PathBuf,
    junit_path: PathBuf,
) -> Result<(), String> {
    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if let Some(parent) = junit_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(
        json_path,
        serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let junit = if report.status == "passed" {
        "<testsuite name=\"virtual-capture\" tests=\"1\" failures=\"0\"><testcase classname=\"capture.client-path\" name=\"deterministic-source-journal-upload-manifest\"/></testsuite>\n".to_owned()
    } else {
        "<testsuite name=\"virtual-capture\" tests=\"1\" failures=\"1\"><testcase classname=\"capture.client-path\" name=\"source-derived-media-qualification\"><failure message=\"source-derived fMP4 and playback are blocked\"/></testcase></testsuite>\n".to_owned()
    };
    fs::write(junit_path, junit).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn virtual_backend_has_typed_deterministic_sources_and_interruption_events() {
        let mut backend = VirtualCaptureBackend::default();
        let source_list = backend.enumerate_sources().unwrap();
        assert_eq!(
            source_list
                .iter()
                .filter(|source| source.kind == SourceKind::Display)
                .count(),
            4
        );
        let ids = source_list.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        backend.start(&ids, 42).unwrap();
        let records = std::iter::from_fn(|| backend.next_event().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    record,
                    CaptureEvent::VideoFrame { .. } | CaptureEvent::AudioSamples { .. }
                ))
                .count(),
            7
        );
        assert_eq!(
            records
                .iter()
                .filter(|event| matches!(event, CaptureEvent::VideoFrame { .. }))
                .count(),
            5
        );
        assert_eq!(
            records
                .iter()
                .filter(|event| matches!(event, CaptureEvent::AudioSamples { .. }))
                .count(),
            2
        );
        assert!(records.iter().any(|record| matches!(
            record,
            CaptureEvent::Coverage(CoverageEvent::TopologyChanged { .. })
        )));
        assert!(records.iter().any(|record| matches!(
            record,
            CaptureEvent::Coverage(CoverageEvent::SourceInterrupted { .. })
        )));
        assert!(records.iter().any(|record| matches!(
            record,
            CaptureEvent::Coverage(CoverageEvent::SourceRecovered { .. })
        )));
        let encoded = serde_json::to_vec(&records).unwrap();
        let second = fixture_records(&source_list, 10, 30);
        let second_events = second
            .into_iter()
            .map(record_into_capture_event)
            .collect::<Vec<_>>();
        assert_eq!(encoded, serde_json::to_vec(&second_events).unwrap());

        backend.stop().unwrap();
        assert!(backend.next_event().unwrap().is_none());

        let mut long_run = VirtualCaptureBackend::default();
        long_run.configure_timing(65, 30).unwrap();
        let long_sources = long_run.enumerate_sources().unwrap();
        let long_ids = long_sources
            .iter()
            .map(|source| source.id.clone())
            .collect::<Vec<_>>();
        long_run.start(&long_ids, 0).unwrap();
        let long_records = std::iter::from_fn(|| long_run.next_record()).collect::<Vec<_>>();
        assert_eq!(
            long_records
                .iter()
                .filter(|record| matches!(record, VirtualRecord::SourceData { .. }))
                .count(),
            21
        );
        assert!(long_records
            .iter()
            .filter_map(|record| match record {
                VirtualRecord::SourceData { data } => Some(data.frame().timestamp_ns),
                _ => None,
            })
            .all(|at| at <= 65_000_000_000));
    }

    #[test]
    fn ci_path_persists_coverage_and_completes_client_protocol_against_local_server() {
        let report = run_ci(10, 30, "virtualized-ci-only", "test-source-sha").unwrap();
        assert_eq!(report.status, "blocked");
        assert_eq!(report.source_records.len(), 7);
        assert_eq!(
            report
                .source_records
                .iter()
                .filter(|record| record.source_id == "display:0")
                .count(),
            1
        );
        assert!(report
            .segments
            .iter()
            .all(|segment| segment.media_source.contains("not_generated")));
        assert_eq!(
            report
                .stage_status
                .get("source_derived_media")
                .map(String::as_str),
            Some("blocked")
        );
    }
}
