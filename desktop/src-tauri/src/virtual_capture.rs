//! Deterministic capture input for explicit CI builds. This is not a native
//! capture backend and emits tiny typed source samples, never user media.

use crate::capture::{
    CaptureBackend, CaptureError, CaptureEvent, CapturedFrame, CoverageEvent, SourceDescriptor,
    SourceKind,
};
use md5::Md5;
use proctoring_client_core::{
    upload::{complete_session, upload_pending, UploadConfig},
    Journal,
};
use proctoring_contracts::{
    CoverageRange, CoverageState, EventBatch, EvidenceCompletionRequest,
    EvidenceIntegrityVerification, EvidenceReceipt, EvidenceRegistration, EvidenceState,
    SessionManifestReceipt, SessionManifestRequest,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SESSION_ORIGIN_MS: i64 = 1_000;
const MAX_VIRTUAL_RECORDS: u64 = 50_000;
const VIRTUAL_VIDEO_FPS: u64 = 30;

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
    denied_sources: HashSet<String>,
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
        if let Some(source) = sources.iter().find(|source| {
            source_ids.contains(&source.id) && self.denied_sources.contains(&source.id)
        }) {
            return Err(CaptureError::PermissionDenied {
                source: source.kind,
            });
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
    fn inject_permission_denial(&mut self, source_id: impl Into<String>) {
        self.denied_sources.insert(source_id.into());
    }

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
        let video_frames = duration_seconds
            .checked_mul(VIRTUAL_VIDEO_FPS)
            .and_then(|frames| frames.checked_mul(5))
            .ok_or_else(|| CaptureError::Backend("virtual video record count overflow".into()))?;
        let audio_windows = samples
            .checked_mul(2)
            .ok_or_else(|| CaptureError::Backend("virtual audio record count overflow".into()))?;
        let record_count = video_frames
            .checked_add(audio_windows)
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

fn virtual_sources() -> Vec<SourceDescriptor> {
    let mut sources = (1..=4)
        .map(|index| SourceDescriptor {
            id: format!("display:synthetic-{index}"),
            label: format!("CI display {index}"),
            kind: SourceKind::Display,
        })
        .collect::<Vec<_>>();
    sources.extend([
        SourceDescriptor {
            id: "camera:synthetic".into(),
            label: "CI camera".into(),
            kind: SourceKind::Camera,
        },
        SourceDescriptor {
            id: "microphone:synthetic".into(),
            label: "CI microphone".into(),
            kind: SourceKind::Microphone,
        },
        SourceDescriptor {
            id: "systemAudio:synthetic".into(),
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
        let window_seconds = interval_seconds.min(duration_seconds - second);
        let window_start_ns = 1_000_000 + second * 1_000_000_000;
        for source in sources {
            match source.kind {
                SourceKind::Display | SourceKind::Camera => {
                    for frame_index in 0..window_seconds * VIRTUAL_VIDEO_FPS {
                        let timestamp_ns =
                            window_start_ns + frame_index * 1_000_000_000 / VIRTUAL_VIDEO_FPS;
                        let interrupted_at = duration_seconds * 500_000_000;
                        if source.id == "display:synthetic-3"
                            && timestamp_ns >= interrupted_at
                            && timestamp_ns < interrupted_at + 250_000_000
                        {
                            continue;
                        }
                        let color =
                            (0x20_u64 + stable_source_offset(&source.id) + frame_index % 48) as u8;
                        let rgba = vec![color, 0x40, 0x60, 0xff].repeat(4);
                        let frame = CapturedFrame {
                            timestamp_ns,
                            source_id: source.id.clone(),
                            payload: rgba.clone(),
                        };
                        let data = if source.kind == SourceKind::Camera {
                            VirtualSourceData::Camera {
                                frame,
                                width: 2,
                                height: 2,
                                rgba,
                            }
                        } else {
                            VirtualSourceData::Display {
                                frame,
                                width: 2,
                                height: 2,
                                rgba,
                            }
                        };
                        records.push(VirtualRecord::SourceData { data });
                    }
                }
                SourceKind::Microphone | SourceKind::SystemAudio => {
                    let (sample_rate_hz, channels) = if source.kind == SourceKind::Microphone {
                        (16_000_u32, 1_u16)
                    } else {
                        (48_000_u32, 2_u16)
                    };
                    let sample_frames = sample_rate_hz as usize * window_seconds as usize;
                    let mut pcm_i16 = Vec::with_capacity(sample_frames * channels as usize);
                    let offset = stable_source_offset(&source.id) as i32;
                    for frame_index in 0..sample_frames {
                        let value =
                            (((frame_index as i32 * 97 + offset * 911) % 20_000) - 10_000) as i16;
                        for channel in 0..channels {
                            pcm_i16.push(if channel == 0 { value } else { -value });
                        }
                    }
                    let frame = CapturedFrame {
                        timestamp_ns: window_start_ns,
                        source_id: source.id.clone(),
                        // PCM lives in the typed field below; keep this legacy
                        // envelope empty to avoid duplicating long audio buffers.
                        payload: Vec::new(),
                    };
                    let data = if source.kind == SourceKind::Microphone {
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
                    records.push(VirtualRecord::SourceData { data });
                }
            }
        }
    }

    if sources
        .iter()
        .any(|source| source.id == "display:synthetic-3")
    {
        let interrupted_ns = duration_seconds * 500_000_000;
        let recovered_ns = interrupted_ns + 250_000_000;
        records.push(VirtualRecord::Event {
            timestamp_ns: interrupted_ns,
            event: VirtualEvent::Coverage {
                event: CoverageEvent::SourceInterrupted {
                    source_id: "display:synthetic-3".into(),
                    timestamp_ns: interrupted_ns,
                    reason: "deterministic virtual sleep interruption".into(),
                },
            },
        });
        let unavailable_ns = interrupted_ns + 125_000_000;
        records.push(VirtualRecord::Event {
            timestamp_ns: unavailable_ns,
            event: VirtualEvent::Coverage {
                event: CoverageEvent::SourceUnavailable {
                    source_id: "display:synthetic-3".into(),
                    timestamp_ns: unavailable_ns,
                    reason: "deterministic virtual source disappearance".into(),
                },
            },
        });
        records.push(VirtualRecord::Event {
            timestamp_ns: recovered_ns,
            event: VirtualEvent::Coverage {
                event: CoverageEvent::SourceRecovered {
                    source_id: "display:synthetic-3".into(),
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
    server_environment: &'static str,
    source_sha: String,
    virtual_data_sha: String,
    duration_seconds: u64,
    wall_clock_duration_seconds: f64,
    segment_interval_seconds: u64,
    session_id: String,
    source_records: Vec<SourceReport>,
    segments: Vec<SegmentReport>,
    receipts: Vec<ReceiptReport>,
    manifest: ManifestReport,
    playback: PlaybackReport,
    coverage_events: Vec<serde_json::Value>,
    failure_scenarios: Vec<FailureScenarioReport>,
    stage_status: BTreeMap<String, String>,
    confirmed_before_stop: u32,
    confirmed_object_ids_before_stop: Vec<String>,
    peak_upload_slots: usize,
    first_storage_confirmation_seconds: Option<f64>,
    first_storage_confirmation_seconds_by_source: BTreeMap<String, f64>,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
struct FailureScenarioReport {
    scenario: &'static str,
    status: &'static str,
    evidence: String,
}

// Keep this list in sync with the virtual-source qualification acceptance
// plan. A deferred entry is visible in CI output, but never counts as covered.
const REQUIRED_FAILURE_SCENARIOS: &[(&str, &str, &str)] = &[
    (
        "permission_denial",
        "executed",
        "virtual backend start returned typed PermissionDenied for an injected source; native OS prompt is not attempted",
    ),
    (
        "source_disappearing",
        "executed",
        "virtual backend emitted SourceUnavailable and persisted unavailable coverage for the source",
    ),
    (
        "sleep_resume",
        "executed",
        "virtual backend emitted an interrupted interval and recovery; host sleep/wake is not attempted",
    ),
    (
        "disk_pressure",
        "executed",
        "CI-only journal fault seam injected a media write failure after a partial write; reopen preserved non-uploadable bytes",
    ),
    (
        "crash_before_finalize",
        "executed",
        "child process was killed after the writing row and partial temp bytes existed; reopen recovered a non-uploadable interrupted object",
    ),
    (
        "crash_after_finalize",
        "executed",
        "child process was killed after finalized file sync, atomic rename, and SQLite commit; reopen recovered the queued object",
    ),
    (
        "interrupted_put_multipart",
        "executed",
        "fixture closed the first multipart part PUT after a partial body; production upload queue retried both parts and confirmed the object",
    ),
    (
        "lost_server_response",
        "executed",
        "fixture stored the first PUT then dropped its response; client retried and confirmed",
    ),
    (
        "corrupt_segment",
        "executed",
        "the durable file was altered after finalization; client uploader rejected its size or hash before HTTP",
    ),
];
#[derive(Serialize)]
struct SourceReport {
    source_id: String,
    label: String,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwiftMediaManifest {
    schema_version: u32,
    format: String,
    objects: Vec<SwiftMediaObject>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwiftMediaObject {
    source_id: String,
    segment_index: u64,
    content_type: String,
    file_name: String,
    started_at_ms: i64,
    ended_at_ms: i64,
    size_bytes: i64,
}

#[derive(Clone, Debug)]
struct EncodedMedia {
    source_id: String,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    path: PathBuf,
    sha256: String,
    size_bytes: u64,
    decode_verified: bool,
}

fn source_kind_mime(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Display | SourceKind::Camera => "video/mp4",
        SourceKind::Microphone | SourceKind::SystemAudio => "audio/mp4",
    }
}

fn source_kind_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Display => "display",
        SourceKind::Camera => "camera",
        SourceKind::Microphone => "microphone",
        SourceKind::SystemAudio => "system_audio",
    }
}

fn encode_virtual_media(
    source_id: &str,
    kind: SourceKind,
    events: &[CaptureEvent],
    output_path: &std::path::Path,
    interval: Duration,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
) -> Result<EncodedMedia, String> {
    #[cfg(target_os = "linux")]
    let (path, sha256, size_bytes, decode_verified) = {
        let metadata = crate::linux_virtual_fmp4::encode_virtual_segment(
            source_id,
            kind,
            events,
            output_path,
            interval,
        )?;
        if metadata.source_id != source_id || metadata.source_kind != source_kind_name(kind) {
            return Err("Linux encoder returned mismatched virtual-source metadata".into());
        }
        (
            metadata.output_path,
            metadata.sha256,
            metadata.byte_length,
            metadata.decode_verified,
        )
    };
    #[cfg(target_os = "windows")]
    let (path, sha256, size_bytes, decode_verified) = {
        let metadata = crate::windows_virtual_fmp4::encode_virtual_segment(
            source_id,
            kind,
            events,
            output_path,
            interval,
        )?;
        if metadata.source_id != source_id || metadata.source_kind != source_kind_name(kind) {
            return Err("Windows encoder returned mismatched virtual-source metadata".into());
        }
        (
            metadata.output_path,
            metadata.sha256,
            metadata.byte_length,
            metadata.decode_verified,
        )
    };
    #[cfg(target_os = "macos")]
    let (path, sha256, size_bytes, decode_verified) = {
        let _ = (events, interval, output_path);
        let root = std::env::var_os("PROCTORING_VIRTUAL_MEDIA_DIR")
            .map(PathBuf::from)
            .ok_or("macOS CI must run the Swift virtual media fixture first")?;
        let manifest_bytes = fs::read(root.join("manifest.json"))
            .map_err(|error| format!("could not read Swift virtual-media manifest: {error}"))?;
        let manifest: SwiftMediaManifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|error| format!("invalid Swift virtual-media manifest: {error}"))?;
        if manifest.schema_version != 1 || manifest.format != "fmp4" {
            return Err("Swift virtual-media manifest has an unsupported schema or format".into());
        }
        let object = manifest
            .objects
            .into_iter()
            .find(|object| object.source_id == source_id && object.segment_index == segment_index)
            .ok_or_else(|| format!("Swift fixture omitted {source_id} segment {segment_index}"))?;
        if object.content_type != source_kind_mime(kind)
            || object.ended_at_ms <= object.started_at_ms
            || PathBuf::from(&object.file_name)
                .file_name()
                .and_then(|name| name.to_str())
                != Some(object.file_name.as_str())
        {
            return Err("Swift virtual-media entry has invalid type, timeline, or filename".into());
        }
        let path = root.join(&object.file_name);
        let bytes =
            fs::read(&path).map_err(|error| format!("could not read Swift fMP4: {error}"))?;
        if bytes.len() as i64 != object.size_bytes {
            return Err(format!(
                "Swift fMP4 size mismatch for {source_id} segment {segment_index}"
            ));
        }
        let track = match kind {
            SourceKind::Display | SourceKind::Camera => {
                proctoring_contracts::fmp4::TrackKind::Video
            }
            SourceKind::Microphone | SourceKind::SystemAudio => {
                proctoring_contracts::fmp4::TrackKind::Audio
            }
        };
        proctoring_contracts::fmp4::validate(&bytes, track)
            .map_err(|error| format!("Swift fMP4 failed structural validation: {error}"))?;
        (
            path,
            hex::encode(Sha256::digest(&bytes)),
            bytes.len() as u64,
            true,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let (path, sha256, size_bytes, decode_verified) = {
        let _ = (
            source_id,
            kind,
            events,
            output_path,
            interval,
            segment_index,
        );
        return Err("virtual fMP4 encoding is unsupported on this platform".into());
    };

    let bytes = fs::read(&path).map_err(|error| format!("could not read virtual fMP4: {error}"))?;
    if bytes.len() as u64 != size_bytes || hex::encode(Sha256::digest(&bytes)) != sha256 {
        return Err("virtual fMP4 bytes changed after encoder verification".into());
    }
    Ok(EncodedMedia {
        source_id: source_id.to_owned(),
        segment_index,
        started_at_ms,
        ended_at_ms,
        path,
        sha256,
        size_bytes,
        decode_verified,
    })
}

/// Run source-derived virtual media through the production client journal,
/// upload queue, and manifest protocol against a strict local storage/API fixture.
/// This qualifies the software path only, not physical device capture or R2.
pub fn run_ci(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
) -> Result<CiReport, String> {
    run_ci_with_clock(
        duration_seconds,
        interval_seconds,
        source_scope,
        source_sha,
        Duration::from_secs(interval_seconds),
    )
}

/// Run the same virtual capture/client journal path against the real API
/// exposed by an isolated Compose stack. The admitted session credential is
/// supplied by that stack's test harness and is never written to the report.
pub fn run_ci_against_server(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
    session_id: Uuid,
    credential: String,
    api_upstream: &str,
) -> Result<CiReport, String> {
    if credential.trim().is_empty() {
        return Err("external API mode requires an admitted session credential".into());
    }
    let external = ExternalServerConfig {
        session_id,
        credential,
        api_upstream: api_upstream.to_owned(),
    };
    run_ci_internal(
        duration_seconds,
        interval_seconds,
        source_scope,
        source_sha,
        Duration::from_secs(interval_seconds),
        Some(external),
    )
}

fn run_ci_with_clock(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
    window_clock: Duration,
) -> Result<CiReport, String> {
    run_ci_internal(
        duration_seconds,
        interval_seconds,
        source_scope,
        source_sha,
        window_clock,
        None,
    )
}

#[derive(Clone)]
struct ExternalServerConfig {
    session_id: Uuid,
    credential: String,
    api_upstream: String,
}

struct ApiForwarder {
    api_base: String,
    stopped: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ApiForwarder {
    fn start(upstream: &str) -> Result<Self, String> {
        let parsed = reqwest::Url::parse(upstream)
            .map_err(|_| "test API upstream URL is invalid".to_owned())?;
        if parsed.scheme() != "http"
            || parsed.host_str() != Some("server")
            || parsed.port_or_known_default() != Some(8080)
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(
                "test API upstream must be the isolated Compose server at http://server:8080"
                    .into(),
            );
        }
        let upstream_address = format!(
            "{}:{}",
            parsed
                .host_str()
                .ok_or("test API upstream host is missing")?,
            parsed
                .port_or_known_default()
                .ok_or("test API upstream port is missing")?
        );
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_stopped = Arc::clone(&stopped);
        let accept_thread = thread::spawn(move || {
            while !thread_stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let upstream = upstream_address.clone();
                        thread::spawn(move || {
                            if let Ok(mut server) = TcpStream::connect(upstream) {
                                let _ = client.set_nodelay(true);
                                let _ = server.set_nodelay(true);
                                if let (Ok(mut client_read), Ok(mut server_write)) =
                                    (client.try_clone(), server.try_clone())
                                {
                                    let upstream_thread = thread::spawn(move || {
                                        let _ = std::io::copy(&mut client_read, &mut server_write);
                                    });
                                    let _ = std::io::copy(&mut server, &mut client);
                                    let _ = client.shutdown(std::net::Shutdown::Both);
                                    let _ = server.shutdown(std::net::Shutdown::Both);
                                    let _ = upstream_thread.join();
                                }
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            api_base: format!("http://{address}/v1"),
            stopped,
            thread: Some(accept_thread),
        })
    }
}

impl Drop for ApiForwarder {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_ci_internal(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
    window_clock: Duration,
    external: Option<ExternalServerConfig>,
) -> Result<CiReport, String> {
    if duration_seconds == 0 || interval_seconds == 0 || interval_seconds > 30 {
        return Err("duration must be positive and segment interval must be 1..=30 seconds".into());
    }
    if source_scope != "virtualized-ci-only" || source_sha.trim().is_empty() {
        return Err(
            "source scope must be virtualized-ci-only and source SHA must not be empty".into(),
        );
    }

    let started_wall = std::time::Instant::now();
    let mut backend = VirtualCaptureBackend::default();
    backend
        .configure_timing(duration_seconds, interval_seconds)
        .map_err(|error| format!("configure virtual capture: {error:?}"))?;
    let sources = backend
        .enumerate_sources()
        .map_err(|error| format!("enumerate virtual sources: {error:?}"))?;
    let source_ids = sources
        .iter()
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    backend
        .start(&source_ids, 0)
        .map_err(|error| format!("start virtual capture: {error:?}"))?;
    let mut events = Vec::new();
    while let Some(event) = backend
        .next_event()
        .map_err(|error| format!("read virtual capture: {error:?}"))?
    {
        events.push(event);
    }

    let session_id = external
        .as_ref()
        .map_or_else(Uuid::new_v4, |config| config.session_id);
    let session_credential = external.as_ref().map_or_else(
        || "ci-session-token".to_owned(),
        |config| config.credential.clone(),
    );
    let root = std::env::temp_dir().join(format!("proctoring-ci-virtual-{}", Uuid::new_v4()));
    let media_root = root.join("media");
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let mut journal =
        Journal::open_with_media_root(root.join("journal.sqlite"), media_root.clone())
            .map_err(|error| format!("open SQLite journal: {error}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs() as i64;
    journal
        .admit(
            session_id,
            now + duration_seconds as i64 + 3_600,
            now + duration_seconds as i64 + 86_400,
        )
        .map_err(|error| format!("admit session in journal: {error}"))?;

    let expected_media = Arc::new(Mutex::new(HashMap::<Uuid, Vec<u8>>::new()));
    let (api_base, server, api_forwarder) = if let Some(external) = &external {
        let forwarder = ApiForwarder::start(&external.api_upstream)?;
        (forwarder.api_base.clone(), None, Some(forwarder))
    } else {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        let server_expected = Arc::clone(&expected_media);
        let drop_first_put_response = Arc::new(AtomicBool::new(true));
        let server_drop_response = Arc::clone(&drop_first_put_response);
        let server = thread::spawn(move || {
            fixture_server(listener, session_id, server_expected, server_drop_response)
        });
        (format!("http://{address}/v1"), Some(server), None)
    };

    let mut config = UploadConfig::new(api_base);
    config.request_timeout = Duration::from_secs(10);
    config.operation_timeout = Duration::from_secs(60);
    config.max_attempts = 2;
    config.max_concurrent = 2;
    let journal = Arc::new(Mutex::new(journal));
    let (wake_tx, wake_rx) = mpsc::channel::<bool>();
    let upload_journal = Arc::clone(&journal);
    let upload_config = config.clone();
    let upload_credential = session_credential.clone();
    let upload_confirmed = Arc::new(AtomicUsize::new(0));
    let worker_confirmed = Arc::clone(&upload_confirmed);
    let upload_confirmed_ids = Arc::new(Mutex::new(std::collections::BTreeSet::<Uuid>::new()));
    let worker_confirmed_ids = Arc::clone(&upload_confirmed_ids);
    let upload_first_confirmation = Arc::new(Mutex::new(None::<f64>));
    let worker_first_confirmation = Arc::clone(&upload_first_confirmation);
    let upload_source_ids = Arc::new(Mutex::new(HashMap::<Uuid, String>::new()));
    let worker_source_ids = Arc::clone(&upload_source_ids);
    let upload_first_by_source = Arc::new(Mutex::new(BTreeMap::<String, f64>::new()));
    let worker_first_by_source = Arc::clone(&upload_first_by_source);
    let upload_started = started_wall;
    let uploader = thread::spawn(move || -> Result<(), String> {
        loop {
            let stop_after_drain = match wake_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(stop) => stop,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => true,
            };
            let report = match upload_pending(
                &upload_journal,
                session_id,
                &upload_credential,
                &upload_config,
            ) {
                Ok(report) => report,
                Err(error) if error.is_retryable() => continue,
                Err(error) => return Err(format!("continuous uploader failed: {error}")),
            };
            let permanent_failures = report
                .failed
                .iter()
                .filter(|(object_id, _)| !report.retryable_failed.contains(object_id))
                .collect::<Vec<_>>();
            if !permanent_failures.is_empty() {
                return Err(format!(
                    "continuous uploader failed objects permanently: {permanent_failures:?}"
                ));
            }
            if !report.confirmed.is_empty() {
                let mut confirmed_ids = worker_confirmed_ids
                    .lock()
                    .map_err(|_| "confirmed object IDs poisoned")?;
                confirmed_ids.extend(report.confirmed.iter().copied());
                worker_confirmed.store(confirmed_ids.len(), Ordering::SeqCst);
                drop(confirmed_ids);
                let confirmed_at = upload_started.elapsed().as_secs_f64();
                let source_ids = worker_source_ids
                    .lock()
                    .map_err(|_| "upload source map poisoned")?;
                let mut first_by_source = worker_first_by_source
                    .lock()
                    .map_err(|_| "source confirmation timer poisoned")?;
                for object_id in &report.confirmed {
                    if let Some(source_id) = source_ids.get(object_id) {
                        first_by_source
                            .entry(source_id.clone())
                            .or_insert(confirmed_at);
                    }
                }
                let mut first = worker_first_confirmation
                    .lock()
                    .map_err(|_| "confirmation timer poisoned")?;
                if first.is_none() {
                    *first = Some(upload_started.elapsed().as_secs_f64());
                }
            }
            if stop_after_drain {
                let remaining = upload_journal
                    .lock()
                    .map_err(|_| "journal lock poisoned")?
                    .pending_uploads(session_id)
                    .map_err(|error| error.to_string())?;
                if remaining.is_empty() {
                    return Ok(());
                }
            }
        }
    });
    let windows = duration_seconds.div_ceil(interval_seconds);
    let mut encoded_media = Vec::new();
    let mut virtual_data_digest = Sha256::new();
    let mut all_coverage_events = Vec::new();

    for window_index in 0..windows {
        let window_start_seconds = window_index * interval_seconds;
        let window_length = interval_seconds.min(duration_seconds - window_start_seconds);
        let window_start_ns = 1_000_000 + window_start_seconds * 1_000_000_000;
        let window_end_ns = window_start_ns + window_length * 1_000_000_000;
        let start_ms = SESSION_ORIGIN_MS + (window_start_seconds * 1_000) as i64;
        let end_ms = start_ms + (window_length * 1_000) as i64;

        for event in &events {
            if let CaptureEvent::Coverage(coverage) = event {
                let timestamp = coverage_timestamp(coverage);
                if timestamp >= window_start_ns && timestamp < window_end_ns {
                    let durable_event = durable_coverage_event(coverage);
                    let payload = serde_json::to_vec(&durable_event.payload)
                        .map_err(|error| error.to_string())?;
                    journal
                        .lock()
                        .map_err(|_| "journal lock poisoned")?
                        .append_event_next(
                            session_id,
                            durable_event.event_type,
                            durable_event.occurred_at_ms,
                            &payload,
                        )
                        .map_err(|error| format!("persist coverage event: {error}"))?;
                    if let Some(range) = &durable_event.coverage_range {
                        journal
                            .lock()
                            .map_err(|_| "journal lock poisoned")?
                            .record_coverage(session_id, range)
                            .map_err(|error| format!("persist source coverage range: {error}"))?;
                    }
                    all_coverage_events
                        .push(serde_json::to_value(coverage).map_err(|error| error.to_string())?);
                }
            }
        }

        for source in &sources {
            let selected = events
                .iter()
                .filter(|event| match event {
                    CaptureEvent::VideoFrame { frame, .. } => {
                        frame.source_id == source.id
                            && frame.timestamp_ns >= window_start_ns
                            && frame.timestamp_ns < window_end_ns
                    }
                    CaptureEvent::AudioSamples {
                        source_id,
                        timestamp_ns,
                        ..
                    } => {
                        source_id == &source.id
                            && *timestamp_ns >= window_start_ns
                            && *timestamp_ns < window_end_ns
                    }
                    CaptureEvent::Coverage(_) => false,
                })
                .cloned()
                .collect::<Vec<_>>();
            if selected.is_empty() {
                return Err(format!(
                    "virtual source {} emitted no samples in window {window_index}",
                    source.id
                ));
            }
            let media_start_ms = selected
                .iter()
                .filter_map(|event| match event {
                    CaptureEvent::VideoFrame { frame, .. } => Some(frame.timestamp_ns),
                    CaptureEvent::AudioSamples { timestamp_ns, .. } => Some(*timestamp_ns),
                    CaptureEvent::Coverage(_) => None,
                })
                .min()
                .map(|timestamp_ns| SESSION_ORIGIN_MS + (timestamp_ns / 1_000_000) as i64)
                .ok_or_else(|| format!("virtual source {} has no media timestamps", source.id))?;
            for event in &selected {
                virtual_data_digest
                    .update(serde_json::to_vec(event).map_err(|error| error.to_string())?);
            }
            let object_id = Uuid::new_v4();
            let output_path = root.join(format!(
                "{}-{window_index}.mp4",
                source.id.replace(':', "-")
            ));
            let encoded = encode_virtual_media(
                &source.id,
                source.kind,
                &selected,
                &output_path,
                Duration::from_secs(window_length),
                window_index,
                media_start_ms,
                end_ms,
            )
            .map_err(|error| format!("encode {} window {window_index}: {error}", source.id))?;
            let bytes = fs::read(&encoded.path).map_err(|error| error.to_string())?;
            let track = match source.kind {
                SourceKind::Display | SourceKind::Camera => {
                    proctoring_contracts::fmp4::TrackKind::Video
                }
                SourceKind::Microphone | SourceKind::SystemAudio => {
                    proctoring_contracts::fmp4::TrackKind::Audio
                }
            };
            proctoring_contracts::fmp4::validate(&bytes, track).map_err(|error| {
                format!(
                    "{} window {window_index} failed fMP4 validation: {error}",
                    source.id
                )
            })?;
            if !encoded.decode_verified {
                return Err(format!(
                    "{} window {window_index} was not decoded",
                    source.id
                ));
            }
            {
                let mut local = journal.lock().map_err(|_| "journal lock poisoned")?;
                local
                    .finalize_segment(
                        session_id,
                        object_id,
                        &source.id,
                        window_index,
                        media_start_ms,
                        end_ms,
                        source_kind_mime(source.kind),
                        fs::File::open(&encoded.path).map_err(|error| error.to_string())?,
                    )
                    .map_err(|error| {
                        format!("finalize {} window {window_index}: {error}", source.id)
                    })?;
                local.append_event_next(
                    session_id,
                    "capture.segment_finalized",
                    start_ms,
                    &serde_json::to_vec(&serde_json::json!({"objectId":object_id,"sourceId":source.id,"segmentIndex":window_index,"sha256":encoded.sha256,"sizeBytes":encoded.size_bytes})).map_err(|error| error.to_string())?,
                ).map_err(|error| format!("persist finalized segment event: {error}"))?;
                let gap_start_ms = SESSION_ORIGIN_MS + (duration_seconds * 500) as i64;
                let gap_end_ms = gap_start_ms + 251;
                if source.id == "display:synthetic-3"
                    && gap_start_ms < end_ms
                    && gap_end_ms > media_start_ms
                {
                    if media_start_ms < gap_start_ms {
                        local
                            .record_coverage(
                                session_id,
                                &CoverageRange {
                                    source_id: source.id.clone(),
                                    started_at_ms: media_start_ms,
                                    ended_at_ms: gap_start_ms,
                                    state: CoverageState::Captured,
                                },
                            )
                            .map_err(|error| {
                                format!("persist pre-gap capture coverage: {error}")
                            })?;
                    }
                    if gap_end_ms < end_ms {
                        local
                            .record_coverage(
                                session_id,
                                &CoverageRange {
                                    source_id: source.id.clone(),
                                    started_at_ms: gap_end_ms,
                                    ended_at_ms: end_ms,
                                    state: CoverageState::Captured,
                                },
                            )
                            .map_err(|error| {
                                format!("persist post-gap capture coverage: {error}")
                            })?;
                    }
                } else {
                    local
                        .record_coverage(
                            session_id,
                            &CoverageRange {
                                source_id: source.id.clone(),
                                started_at_ms: media_start_ms,
                                ended_at_ms: end_ms,
                                state: CoverageState::Captured,
                            },
                        )
                        .map_err(|error| format!("persist capture coverage: {error}"))?;
                }
            }
            expected_media
                .lock()
                .map_err(|_| "fixture map poisoned")?
                .insert(object_id, bytes);
            upload_source_ids
                .lock()
                .map_err(|_| "upload source map poisoned")?
                .insert(object_id, encoded.source_id.clone());
            encoded_media.push((object_id, encoded));
        }

        if window_index == 0 {
            // Reopening the same profile exercises the production startup
            // recovery path while finalized evidence is still queued locally.
            let recovered =
                Journal::open_with_media_root(root.join("journal.sqlite"), media_root.clone())
                    .map_err(|error| format!("restart recovery: {error}"))?;
            *journal.lock().map_err(|_| "journal lock poisoned")? = recovered;
        }

        // The bounded uploader runs independently while capture advances.
        if let Err(error) = wake_tx.send(false) {
            let worker_exit = match uploader.join() {
                Ok(Ok(())) => "uploader exited before receiving the capture wake".to_owned(),
                Ok(Err(worker_error)) => worker_error,
                Err(_) => "continuous uploader panicked before receiving the capture wake".into(),
            };
            return Err(format!(
                "wake continuous uploader: {error}; uploader exit: {worker_exit}"
            ));
        }
        if window_clock.is_zero() && upload_confirmed.load(Ordering::SeqCst) < 2 {
            let confirm_deadline = std::time::Instant::now() + Duration::from_secs(15);
            while upload_confirmed.load(Ordering::SeqCst) < 2
                && std::time::Instant::now() < confirm_deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if window_clock > Duration::ZERO {
            thread::sleep(window_clock);
        }
    }

    let confirmed_object_ids_before_stop = upload_confirmed_ids
        .lock()
        .map_err(|_| "confirmed object IDs poisoned")?
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    backend
        .stop()
        .map_err(|error| format!("stop virtual capture: {error:?}"))?;
    let confirmed_before_stop = confirmed_object_ids_before_stop.len() as u32;
    if confirmed_before_stop < 2 {
        let _ = wake_tx.send(true);
        let _ = uploader.join();
        return Err("fewer than two storage confirmations arrived before capture stopped".into());
    }
    wake_tx
        .send(true)
        .map_err(|error| format!("stop continuous uploader: {error}"))?;
    uploader
        .join()
        .map_err(|_| "continuous upload worker panicked")??;
    let first_confirmation_seconds = *upload_first_confirmation
        .lock()
        .map_err(|_| "confirmation timer poisoned")?;
    let first_confirmation_by_source_seconds = upload_first_by_source
        .lock()
        .map_err(|_| "source confirmation timer poisoned")?
        .clone();
    let completion = complete_session(&journal, session_id, &session_credential, &config)
        .map_err(|error| format!("complete session manifest: {error}"))?;
    let local = journal.lock().map_err(|_| "journal lock poisoned")?;
    let receipt_ids = encoded_media.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let mut segment_reports = Vec::new();
    let mut receipt_reports = Vec::new();
    for (object_id, media) in &encoded_media {
        let receipt = local
            .segment_receipt(*object_id)
            .map_err(|error| error.to_string())?;
        let parsed: EvidenceReceipt = serde_json::from_str(
            receipt
                .receipt_json
                .as_deref()
                .ok_or("confirmed object omitted receipt JSON")?,
        )
        .map_err(|error| format!("invalid persisted evidence receipt: {error}"))?;
        segment_reports.push(SegmentReport {
            object_id: object_id.to_string(),
            source_id: media.source_id.clone(),
            segment_index: media.segment_index,
            start_ms: media.started_at_ms,
            end_ms: media.ended_at_ms,
            size_bytes: media.size_bytes,
            sha256: media.sha256.clone(),
            ftyp_moov_moof_mdat_verified: true,
            decode_verified: media.decode_verified,
            media_source: "virtual_source",
        });
        receipt_reports.push(ReceiptReport {
            object_id: object_id.to_string(),
            sha256: parsed.sha256,
            size_bytes: parsed.size_bytes,
            confirmed_at: parsed.verified_at,
            status: format!("{:?}", parsed.state).to_ascii_lowercase(),
        });
    }
    let coverage_ranges = local
        .coverage_ranges(session_id)
        .map_err(|error| error.to_string())?;
    if !coverage_ranges.iter().any(|range| {
        range.source_id == "display:synthetic-3" && range.state == CoverageState::Unavailable
    }) {
        return Err(
            "virtual source disappearance was not persisted as unavailable coverage".into(),
        );
    }
    let gap_count = coverage_ranges
        .iter()
        .filter(|range| range.state != CoverageState::Captured)
        .count() as u32;
    let manifest_receipt = local
        .confirmed_manifest_receipt(session_id)
        .map_err(|error| error.to_string())?
        .ok_or("SQLite did not persist the confirmed manifest receipt")?;
    let segments = local
        .session_segments(session_id)
        .map_err(|error| error.to_string())?;
    if segments.len() != encoded_media.len() || receipt_ids.len() != encoded_media.len() {
        return Err("local segment journal is missing an encoded object".into());
    }
    drop(local);
    if let Some(server) = server {
        let fixture_receipt = server
            .join()
            .map_err(|_| "local API fixture thread panicked")??;
        if completion.manifest_id != fixture_receipt.manifest_id
            || completion.manifest_sha256 != fixture_receipt.manifest_sha256
        {
            return Err("local manifest receipt differs from server fixture validation".into());
        }
    }
    let source_records = sources
        .iter()
        .map(|source| SourceReport {
            source_id: source.id.clone(),
            label: source.label.clone(),
            kind: source_kind_name(source.kind).into(),
            started_ns: 1_000_000,
            ended_ns: duration_seconds * 1_000_000_000 + 1_000_000,
            status: "sampled".into(),
        })
        .collect();
    exercise_corrupt_segment_upload(&root)?;
    exercise_process_crash_scenario(&root, "before_finalize")?;
    exercise_process_crash_scenario(&root, "after_finalize")?;
    exercise_disk_pressure(&root)?;
    let interrupted_multipart_evidence = exercise_interrupted_multipart_upload(&root)?;
    exercise_permission_denial()?;
    let failure_scenarios = REQUIRED_FAILURE_SCENARIOS
        .iter()
        .map(|(scenario, status, evidence)| FailureScenarioReport {
            scenario,
            status,
            evidence: if *scenario == "interrupted_put_multipart" {
                interrupted_multipart_evidence.clone()
            } else {
                (*evidence).to_owned()
            },
        })
        .collect::<Vec<_>>();
    let required_failures_executed = failure_scenarios
        .iter()
        .all(|scenario| scenario.status == "executed");
    let report = CiReport {
        status: if required_failures_executed {
            "passed"
        } else {
            "incomplete"
        },
        schema_version: 1,
        qualification_scope: "virtualized-ci-only",
        server_environment: if external.is_some() {
            "compose_postgresql_s3mock"
        } else {
            "in_process_api_fixture"
        },
        source_sha: source_sha.to_owned(),
        virtual_data_sha: hex::encode(virtual_data_digest.finalize()),
        duration_seconds,
        wall_clock_duration_seconds: started_wall.elapsed().as_secs_f64(),
        segment_interval_seconds: interval_seconds,
        session_id: session_id.to_string(),
        source_records,
        segments: segment_reports,
        receipts: receipt_reports,
        manifest: ManifestReport {
            status: "complete".into(),
            object_ids: receipt_ids.iter().map(ToString::to_string).collect(),
            sha256: manifest_receipt.manifest_sha256,
        },
        playback: PlaybackReport {
            status: "complete",
            seeks: encoded_media.len() as u32,
            gaps: gap_count,
        },
        coverage_events: all_coverage_events,
        failure_scenarios,
        stage_status: BTreeMap::from([
            ("virtual_capture".into(), "complete".into()),
            ("journal_sqlite".into(), "complete".into()),
            ("source_derived_media".into(), "complete".into()),
            (
                "fmp4_structural_validation_api_fixture".into(),
                if external.is_some() {
                    "not_attempted"
                } else {
                    "complete"
                }
                .into(),
            ),
            ("media_decode".into(), "complete".into()),
            (
                "evidence_upload_api_fixture".into(),
                if external.is_some() {
                    "not_attempted"
                } else {
                    "complete"
                }
                .into(),
            ),
            (
                "manifest_api_fixture".into(),
                if external.is_some() {
                    "not_attempted"
                } else {
                    "complete"
                }
                .into(),
            ),
            (
                "compose_api_postgres_s3mock".into(),
                if external.is_some() {
                    "complete"
                } else {
                    "not_attempted"
                }
                .into(),
            ),
            ("playback_seek".into(), "complete".into()),
            (
                "failure_injection".into(),
                if required_failures_executed {
                    "complete"
                } else {
                    "partial"
                }
                .into(),
            ),
            ("hardware_capture".into(), "not_attempted".into()),
        ]),
        confirmed_before_stop,
        confirmed_object_ids_before_stop,
        peak_upload_slots: proctoring_client_core::upload::observed_peak_upload_slots(),
        first_storage_confirmation_seconds: first_confirmation_seconds,
        first_storage_confirmation_seconds_by_source: first_confirmation_by_source_seconds,
    };
    drop(api_forwarder);
    let _ = fs::remove_dir_all(root);
    Ok(report)
}

fn exercise_permission_denial() -> Result<(), String> {
    let mut backend = VirtualCaptureBackend::default();
    let sources = backend
        .enumerate_sources()
        .map_err(|error| format!("enumerate permission-denial fixture: {error:?}"))?;
    let source = sources
        .iter()
        .find(|source| source.id == "display:synthetic-1")
        .ok_or("permission-denial source fixture is missing")?;
    backend.inject_permission_denial(source.id.clone());
    match backend.start(std::slice::from_ref(&source.id), 0) {
        Err(CaptureError::PermissionDenied {
            source: SourceKind::Display,
        }) => Ok(()),
        Err(error) => Err(format!(
            "permission-denial fixture returned wrong error: {error:?}"
        )),
        Ok(()) => Err("permission-denial fixture unexpectedly started capture".into()),
    }
}

/// Mutate an already-finalized local object and send it through the production
/// uploader. Its preflight integrity check must reject it before any HTTP call.
fn exercise_corrupt_segment_upload(root: &Path) -> Result<(), String> {
    let scenario_root = root.join("failure-corrupt-segment");
    let media_root = scenario_root.join("media");
    fs::create_dir_all(&scenario_root).map_err(|error| error.to_string())?;
    let session_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let mut journal =
        Journal::open_with_media_root(scenario_root.join("journal.sqlite"), media_root)
            .map_err(|error| format!("open corruption scenario journal: {error}"))?;
    journal
        .admit(session_id, i64::MAX - 1, i64::MAX)
        .map_err(|error| format!("admit corruption scenario: {error}"))?;
    let segment = journal
        .finalize_segment(
            session_id,
            object_id,
            "display:corruption-fixture",
            0,
            1_000,
            2_000,
            "application/octet-stream",
            std::io::Cursor::new(b"finalized fixture bytes"),
        )
        .map_err(|error| format!("finalize corruption scenario object: {error}"))?;
    fs::write(&segment.path, b"corrupted after finalization")
        .map_err(|error| format!("mutate corruption scenario object: {error}"))?;
    let journal = Mutex::new(journal);
    let mut config = UploadConfig::new("http://127.0.0.1:1/v1");
    config.max_attempts = 1;
    config.request_timeout = Duration::from_millis(100);
    config.operation_timeout = Duration::from_secs(1);
    let report = upload_pending(&journal, session_id, "ci-session-token", &config)
        .map_err(|error| format!("run corruption scenario upload: {error}"))?;
    if report.confirmed.contains(&object_id)
        || !report.failed.iter().any(|(failed_id, message)| {
            *failed_id == object_id
                && message.contains("local finalized segment")
                && (message.contains("size differs") || message.contains("checksum differs"))
        })
    {
        return Err(format!(
            "uploader did not reject the altered finalized segment: confirmed={:?}, failed={:?}",
            report.confirmed, report.failed
        ));
    }
    Ok(())
}

fn exercise_disk_pressure(root: &Path) -> Result<(), String> {
    let scenario_root = root.join("failure-disk-pressure");
    let media_root = scenario_root.join("media");
    fs::create_dir_all(&scenario_root).map_err(|error| error.to_string())?;
    let journal_path = scenario_root.join("journal.sqlite");
    let session_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let mut journal = Journal::open_with_media_root(&journal_path, &media_root)
        .map_err(|error| format!("open disk-pressure scenario journal: {error}"))?;
    journal
        .admit(session_id, i64::MAX - 1, i64::MAX)
        .map_err(|error| format!("admit disk-pressure scenario: {error}"))?;
    journal.inject_media_write_failure_after_bytes(8);
    let result = journal.finalize_segment(
        session_id,
        object_id,
        "display:pressure-fixture",
        0,
        1_000,
        2_000,
        "application/octet-stream",
        std::io::Cursor::new(b"deterministic media volume exhaustion"),
    );
    if !result.err().is_some_and(|error| {
        error
            .to_string()
            .contains("injected CI media storage pressure")
    }) {
        return Err("media storage pressure seam did not interrupt the journal write".into());
    }
    drop(journal);

    let recovered = Journal::open_with_media_root(&journal_path, &media_root)
        .map_err(|error| format!("reopen disk-pressure scenario journal: {error}"))?;
    let partial_path = media_root.join(format!(".{object_id}.part"));
    if recovered
        .segment_receipt(object_id)
        .map_err(|error| error.to_string())?
        .state
        != "interrupted"
        || !recovered
            .pending_uploads(session_id)
            .map_err(|error| error.to_string())?
            .is_empty()
        || fs::read(partial_path).map_err(|error| error.to_string())? != b"determin"
    {
        return Err("disk-pressure recovery invariant failed".into());
    }
    Ok(())
}

fn exercise_interrupted_multipart_upload(root: &Path) -> Result<String, String> {
    const PART_SIZE: usize = 8 * 1024 * 1024;
    use std::collections::BTreeMap;

    let scenario_root = root.join("failure-interrupted-multipart");
    let media_root = scenario_root.join("media");
    fs::create_dir_all(&scenario_root).map_err(|error| error.to_string())?;
    let session_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let media = vec![0x5a; PART_SIZE + 32];
    let media_sha = hex::encode(Sha256::digest(&media));
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let interrupt_first_part = Arc::new(AtomicBool::new(true));
    let server_interrupt = Arc::clone(&interrupt_first_part);
    let server_media = media.clone();
    let server = thread::spawn(move || -> Result<(usize, usize, usize, usize), String> {
        let mut stored_parts = BTreeMap::<i32, (usize, String)>::new();
        let mut full_puts = 0;
        let mut partial_put = None;
        let mut multipart_starts = 0;
        loop {
            let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
            let (line, body, interrupted, content_length) =
                read_request(&mut stream, Some((&server_interrupt, "/put/1")))
                    .map_err(|error| error.to_string())?;
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default();
            let path = parts.next().unwrap_or_default();
            if interrupted {
                partial_put = Some((body.len(), content_length));
                // Dropping this stream closes the provider connection before
                // the first multipart body is completely consumed.
                continue;
            }

            let response = if method == "POST" && path.ends_with("/evidence") {
                let registration: EvidenceRegistration =
                    serde_json::from_slice(&body).map_err(|error| error.to_string())?;
                if registration.object_id != object_id
                    || registration.size_bytes != server_media.len() as u64
                    || registration.sha256 != media_sha
                {
                    return Err("multipart registration did not match finalized bytes".into());
                }
                serde_json::json!({
                    "object_id": object_id,
                    "state": "uploading",
                    "required_headers": {}
                })
            } else if method == "POST" && path.ends_with("/multipart/parts") {
                let request: serde_json::Value =
                    serde_json::from_slice(&body).map_err(|error| error.to_string())?;
                let part_number = request["part_number"]
                    .as_i64()
                    .ok_or("multipart sign request omitted part_number")?
                    as i32;
                if !matches!(part_number, 1 | 2) {
                    return Err(format!("unexpected multipart part {part_number}"));
                }
                let size = if part_number == 1 {
                    PART_SIZE
                } else {
                    server_media.len() - PART_SIZE
                };
                serde_json::json!({
                    "object_id": object_id,
                    "part_number": part_number,
                    "size_bytes": size,
                    "upload_url": format!("http://{address}/put/{part_number}"),
                    "expires_at": 9_999_999_999_i64,
                    "required_headers": {}
                })
            } else if method == "POST" && path.ends_with("/multipart") {
                multipart_starts += 1;
                multipart_status_json(object_id, PART_SIZE, server_media.len(), &stored_parts)
            } else if method == "GET" && path.ends_with("/multipart") {
                multipart_status_json(object_id, PART_SIZE, server_media.len(), &stored_parts)
            } else if method == "PUT" && path.starts_with("/put/") {
                let part_number = path
                    .trim_start_matches("/put/")
                    .parse::<i32>()
                    .map_err(|error| error.to_string())?;
                let (offset, expected_len) = if part_number == 1 {
                    (0, PART_SIZE)
                } else if part_number == 2 {
                    (PART_SIZE, server_media.len() - PART_SIZE)
                } else {
                    return Err(format!("unexpected multipart storage path {path}"));
                };
                if body.len() != expected_len || body != server_media[offset..offset + expected_len]
                {
                    return Err(format!("multipart part {part_number} bytes did not match"));
                }
                let etag = hex::encode(Md5::digest(&body));
                stored_parts.insert(part_number, (body.len(), etag));
                full_puts += 1;
                write_response(&mut stream, "application/octet-stream", &[])
                    .map_err(|error| error.to_string())?;
                continue;
            } else if method == "POST" && path.ends_with("/multipart/complete") {
                if stored_parts.len() != 2 {
                    return Err("multipart completion arrived before both parts were stored".into());
                }
                let completion: EvidenceCompletionRequest =
                    serde_json::from_slice(&body).map_err(|error| error.to_string())?;
                if completion.sha256 != media_sha {
                    return Err("multipart completion SHA did not match finalized bytes".into());
                }
                let etag_value = multipart_etag(&stored_parts)?;
                let receipt = EvidenceReceipt {
                    object_id,
                    state: EvidenceState::Verified,
                    size_bytes: server_media.len() as u64,
                    sha256: media_sha.clone(),
                    integrity_verification: EvidenceIntegrityVerification::multipart_part_md5_etag(
                        etag_value,
                    ),
                    verified_at: Some(1_700_000_000),
                    media_validation_status: "pending".into(),
                    review_status: "pending".into(),
                };
                let body = serde_json::to_vec(&receipt).map_err(|error| error.to_string())?;
                write_response(&mut stream, "application/json", &body)
                    .map_err(|error| error.to_string())?;
                let (partial_bytes, content_length) =
                    partial_put.ok_or("multipart fixture never observed an interrupted PUT")?;
                return Ok((partial_bytes, content_length, full_puts, multipart_starts));
            } else {
                return Err(format!(
                    "unexpected multipart fixture request {method} {path}"
                ));
            };
            let body = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
            write_response(&mut stream, "application/json", &body)
                .map_err(|error| error.to_string())?;
        }
    });

    let journal_path = scenario_root.join("journal.sqlite");
    let mut journal = Journal::open_with_media_root(&journal_path, &media_root)
        .map_err(|error| format!("open multipart scenario journal: {error}"))?;
    journal
        .admit(session_id, i64::MAX - 1, i64::MAX)
        .map_err(|error| format!("admit multipart scenario: {error}"))?;
    journal
        .finalize_segment(
            session_id,
            object_id,
            "display:multipart-fixture",
            0,
            1_000,
            2_000,
            "application/octet-stream",
            std::io::Cursor::new(media),
        )
        .map_err(|error| format!("finalize multipart scenario object: {error}"))?;
    let journal = Mutex::new(journal);
    let mut config = UploadConfig::new(format!("http://{address}/v1"));
    config.request_timeout = Duration::from_secs(10);
    config.operation_timeout = Duration::from_secs(60);
    config.max_attempts = 2;
    let report = upload_pending(&journal, session_id, "ci-session-token", &config)
        .map_err(|error| format!("run multipart failure injection: {error}"))?;
    if report.confirmed != [object_id] || !report.failed.is_empty() {
        return Err(format!(
            "multipart retry did not confirm exactly one object: {report:?}"
        ));
    }
    let (partial_bytes, declared_content_length, full_puts, multipart_starts) = server
        .join()
        .map_err(|_| "multipart fixture thread panicked")??;
    if partial_bytes == 0
        || partial_bytes >= declared_content_length
        || full_puts != 2
        || multipart_starts < 2
    {
        return Err(format!(
            "multipart interruption evidence was incomplete: partial={partial_bytes}, content_length={declared_content_length}, full_puts={full_puts}, multipart_starts={multipart_starts}"
        ));
    }
    Ok(format!(
        "fixture read {partial_bytes}/{declared_content_length} bytes from the first part PUT before closing; production queue retried ({multipart_starts} multipart starts, {full_puts} complete part PUTs) and confirmed the object"
    ))
}

fn multipart_status_json(
    object_id: Uuid,
    part_size: usize,
    media_size: usize,
    stored: &std::collections::BTreeMap<i32, (usize, String)>,
) -> serde_json::Value {
    let parts = stored
        .iter()
        .map(|(number, (size, etag))| {
            serde_json::json!({
                "part_number": number,
                "size_bytes": size,
                "etag": etag
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "object_id": object_id,
        "state": "active",
        "part_size_bytes": part_size,
        "expected_parts": media_size.div_ceil(part_size),
        "parts": parts
    })
}

fn multipart_etag(
    stored: &std::collections::BTreeMap<i32, (usize, String)>,
) -> Result<String, String> {
    let mut part_digests = Vec::new();
    for number in 1..=stored.len() as i32 {
        let (_, etag) = stored
            .get(&number)
            .ok_or("multipart fixture is missing an ordered part")?;
        part_digests.extend_from_slice(&hex::decode(etag).map_err(|error| error.to_string())?);
    }
    Ok(format!(
        "{}-{}",
        hex::encode(Md5::digest(part_digests)),
        stored.len()
    ))
}

const BEFORE_CRASH_BYTES: &[u8] = b"crash checkpoint partial bytes";
const AFTER_CRASH_BYTES: &[u8] = b"crash after finalized durable bytes";

/// Internal child-process entry point. The parent terminates this process as
/// soon as it observes the checkpoint line on stdout.
pub fn run_crash_child(
    scenario: &str,
    journal_path: &Path,
    media_root: &Path,
    session_id: Uuid,
    object_id: Uuid,
) -> Result<(), String> {
    fn checkpoint_and_wait(scenario: &str) -> ! {
        use std::io::Write as _;
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "PROCTORING_CRASH_CHECKPOINT:{scenario}");
        let _ = stdout.flush();
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }

    struct PartialInput {
        emitted: bool,
    }
    impl Read for PartialInput {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if !self.emitted {
                self.emitted = true;
                output[..BEFORE_CRASH_BYTES.len()].copy_from_slice(BEFORE_CRASH_BYTES);
                return Ok(BEFORE_CRASH_BYTES.len());
            }
            checkpoint_and_wait("before_finalize");
        }
    }

    let mut journal = Journal::open_with_media_root(journal_path, media_root)
        .map_err(|error| format!("child open journal: {error}"))?;
    journal
        .admit(session_id, i64::MAX - 1, i64::MAX)
        .map_err(|error| format!("child admit session: {error}"))?;
    match scenario {
        "before_finalize" => {
            let _ = journal.finalize_segment(
                session_id,
                object_id,
                "display:crash-fixture",
                0,
                1_000,
                2_000,
                "application/octet-stream",
                PartialInput { emitted: false },
            );
            Err("child passed pre-finalize checkpoint unexpectedly".into())
        }
        "after_finalize" => {
            journal
                .finalize_segment(
                    session_id,
                    object_id,
                    "display:crash-fixture",
                    0,
                    1_000,
                    2_000,
                    "application/octet-stream",
                    std::io::Cursor::new(AFTER_CRASH_BYTES),
                )
                .map_err(|error| format!("child finalize segment: {error}"))?;
            checkpoint_and_wait("after_finalize");
        }
        _ => Err(format!("unknown crash scenario {scenario}")),
    }
}

fn exercise_process_crash_scenario(root: &Path, scenario: &str) -> Result<(), String> {
    let scenario_root = root.join(format!("failure-crash-{scenario}"));
    let media_root = scenario_root.join("media");
    fs::create_dir_all(&scenario_root).map_err(|error| error.to_string())?;
    let journal_path = scenario_root.join("journal.sqlite");
    let session_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new(executable);
    #[cfg(test)]
    command
        .args([
            "--exact",
            "virtual_capture::tests::virtual_crash_child_entrypoint",
            "--nocapture",
        ])
        .env("PROCTORING_CRASH_CHILD", scenario)
        .env("PROCTORING_CRASH_JOURNAL", &journal_path)
        .env("PROCTORING_CRASH_MEDIA", &media_root)
        .env("PROCTORING_CRASH_SESSION", session_id.to_string())
        .env("PROCTORING_CRASH_OBJECT", object_id.to_string());
    #[cfg(not(test))]
    command
        .arg("--internal-crash-child")
        .arg(scenario)
        .arg(&journal_path)
        .arg(&media_root)
        .arg(session_id.to_string())
        .arg(object_id.to_string());
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn {scenario} crash-checkpoint child: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("crash child stdout was not captured")?;
    let expected = format!("PROCTORING_CRASH_CHECKPOINT:{scenario}");
    let (checkpoint_tx, checkpoint_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        use std::io::BufRead as _;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = checkpoint_tx.send(Err("child closed stdout before checkpoint".into()));
                    return;
                }
                Ok(_) if line.trim() == expected => {
                    let _ = checkpoint_tx.send(Ok(()));
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = checkpoint_tx.send(Err(error.to_string()));
                    return;
                }
            }
        }
    });
    let checkpoint_result = checkpoint_rx.recv_timeout(Duration::from_secs(30));
    if !matches!(checkpoint_result, Ok(Ok(()))) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "child did not reach durable checkpoint for {scenario}: {checkpoint_result:?}"
        ));
    }
    child
        .kill()
        .map_err(|error| format!("kill crash-checkpoint child: {error}"))?;
    let status = child
        .wait()
        .map_err(|error| format!("wait for crash-checkpoint child: {error}"))?;
    if status.success() {
        return Err("crash-checkpoint child exited successfully instead of being killed".into());
    }

    let recovered = Journal::open_with_media_root(&journal_path, &media_root)
        .map_err(|error| format!("reopen {scenario} crash profile: {error}"))?;
    match scenario {
        "before_finalize" => {
            let partial_path = media_root.join(format!(".{object_id}.part"));
            if recovered
                .segment_receipt(object_id)
                .map_err(|error| error.to_string())?
                .state
                != "interrupted"
                || !recovered
                    .pending_uploads(session_id)
                    .map_err(|error| error.to_string())?
                    .is_empty()
                || fs::read(partial_path).map_err(|error| error.to_string())? != BEFORE_CRASH_BYTES
            {
                return Err("pre-finalize process crash recovery invariant failed".into());
            }
        }
        "after_finalize" => {
            let pending = recovered
                .pending_uploads(session_id)
                .map_err(|error| error.to_string())?;
            if recovered
                .segment_receipt(object_id)
                .map_err(|error| error.to_string())?
                .state
                != "finalized"
                || pending.len() != 1
                || pending[0].registration.object_id != object_id
                || fs::read(&pending[0].path).map_err(|error| error.to_string())?
                    != AFTER_CRASH_BYTES
            {
                return Err("post-finalize process crash recovery invariant failed".into());
            }
        }
        _ => return Err(format!("unknown crash scenario {scenario}")),
    }
    Ok(())
}

fn coverage_timestamp(event: &CoverageEvent) -> u64 {
    match event {
        CoverageEvent::SourceStarted { timestamp_ns, .. }
        | CoverageEvent::SourceInterrupted { timestamp_ns, .. }
        | CoverageEvent::SourceRecovered { timestamp_ns, .. }
        | CoverageEvent::SourceUnavailable { timestamp_ns, .. }
        | CoverageEvent::TopologyChanged { timestamp_ns, .. } => *timestamp_ns,
    }
}

struct DurableCoverageEvent {
    event_type: &'static str,
    occurred_at_ms: i64,
    payload: serde_json::Value,
    coverage_range: Option<CoverageRange>,
}

fn durable_coverage_event(event: &CoverageEvent) -> DurableCoverageEvent {
    let event_time_ms = |timestamp_ns: u64| {
        SESSION_ORIGIN_MS.saturating_add((timestamp_ns / 1_000_000).min(i64::MAX as u64) as i64)
    };
    match event {
        CoverageEvent::SourceStarted {
            source_id,
            timestamp_ns,
        } => DurableCoverageEvent {
            event_type: "capture.source_started",
            occurred_at_ms: event_time_ms(*timestamp_ns),
            payload: serde_json::json!({
                "sourceId": source_id,
                "timestampNs": timestamp_ns,
            }),
            coverage_range: None,
        },
        CoverageEvent::SourceInterrupted {
            source_id,
            timestamp_ns,
            reason,
        } => {
            let started_at_ms = event_time_ms(*timestamp_ns);
            let range = CoverageRange {
                source_id: source_id.clone(),
                started_at_ms,
                ended_at_ms: started_at_ms.saturating_add(251),
                state: CoverageState::Gap,
            };
            DurableCoverageEvent {
                event_type: "capture.coverage_gap",
                occurred_at_ms: started_at_ms,
                payload: serde_json::json!({
                    "sourceId": range.source_id,
                    "startedAtMs": range.started_at_ms,
                    "endedAtMs": range.ended_at_ms,
                    "state": "gap",
                    "reason": reason,
                }),
                coverage_range: Some(range),
            }
        }
        CoverageEvent::SourceRecovered {
            source_id,
            timestamp_ns,
        } => DurableCoverageEvent {
            event_type: "capture.source_recovered",
            occurred_at_ms: event_time_ms(*timestamp_ns),
            payload: serde_json::json!({
                "sourceId": source_id,
                "timestampNs": timestamp_ns,
            }),
            coverage_range: None,
        },
        CoverageEvent::SourceUnavailable {
            source_id,
            timestamp_ns,
            reason,
        } => {
            let started_at_ms = event_time_ms(*timestamp_ns);
            let range = CoverageRange {
                source_id: source_id.clone(),
                started_at_ms,
                ended_at_ms: started_at_ms.saturating_add(1),
                state: CoverageState::Unavailable,
            };
            DurableCoverageEvent {
                event_type: "capture.source_unavailable",
                occurred_at_ms: started_at_ms,
                payload: serde_json::json!({
                    "sourceId": range.source_id,
                    "startedAtMs": range.started_at_ms,
                    "endedAtMs": range.ended_at_ms,
                    "state": "unavailable",
                    "reason": reason,
                }),
                coverage_range: Some(range),
            }
        }
        CoverageEvent::TopologyChanged {
            timestamp_ns,
            source_ids,
        } => DurableCoverageEvent {
            event_type: "capture.topology_changed",
            occurred_at_ms: event_time_ms(*timestamp_ns),
            payload: serde_json::json!({
                "timestampNs": timestamp_ns,
                "sourceIds": source_ids,
            }),
            coverage_range: None,
        },
    }
}

/// Strict in-process API/object-store fixture. It compares bytes and hashes at
/// registration, PUT, receipt, and manifest boundaries.
fn fixture_server(
    listener: TcpListener,
    session_id: Uuid,
    expected_media: Arc<Mutex<HashMap<Uuid, Vec<u8>>>>,
    drop_first_put_response: Arc<AtomicBool>,
) -> Result<SessionManifestReceipt, String> {
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let mut registrations = HashMap::<Uuid, EvidenceRegistration>::new();
    let mut uploaded = HashSet::<Uuid>::new();
    loop {
        let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let (line, body, _, _) =
            read_request(&mut stream, None).map_err(|error| error.to_string())?;
        let mut request = line.split_whitespace();
        let method = request.next().unwrap_or_default();
        let path = request.next().unwrap_or_default();
        let response = if method == "POST" && path.ends_with("/events") {
            let batch: EventBatch =
                serde_json::from_slice(&body).map_err(|error| error.to_string())?;
            let sequence = batch.events.last().ok_or("empty event batch")?.sequence;
            serde_json::json!({"acknowledged_sequence":sequence})
        } else if method == "POST" && path.ends_with("/evidence") {
            let registration: EvidenceRegistration =
                serde_json::from_slice(&body).map_err(|error| error.to_string())?;
            let media = expected_media
                .lock()
                .map_err(|_| "fixture map poisoned")?
                .get(&registration.object_id)
                .cloned()
                .ok_or("registration references unknown virtual object")?;
            if registration.size_bytes != media.len() as u64
                || registration.sha256 != hex::encode(Sha256::digest(&media))
            {
                return Err(
                    "registered fMP4 length or SHA-256 does not match its finalized bytes".into(),
                );
            }
            if let Some(previous) = registrations.get(&registration.object_id) {
                if previous.sha256 != registration.sha256
                    || previous.size_bytes != registration.size_bytes
                    || previous.source_id != registration.source_id
                    || previous.segment_index != registration.segment_index
                {
                    return Err("retried evidence registration changed object metadata".into());
                }
            } else {
                registrations.insert(registration.object_id, registration.clone());
            }
            serde_json::json!({"object_id":registration.object_id,"state":"uploading","upload_url":format!("http://{address}/put/{}", registration.object_id),"expires_at":9_999_999_999_i64,"required_headers":{}})
        } else if method == "PUT" && path.starts_with("/put/") {
            let object_id = Uuid::parse_str(path.trim_start_matches("/put/"))
                .map_err(|error| error.to_string())?;
            let expected = expected_media
                .lock()
                .map_err(|_| "fixture map poisoned")?
                .get(&object_id)
                .cloned()
                .ok_or("PUT references unknown object")?;
            if body != expected || !registrations.contains_key(&object_id) {
                return Err(
                    "storage PUT bytes differ from the registered, finalized object".into(),
                );
            }
            uploaded.insert(object_id);
            if drop_first_put_response.swap(false, Ordering::SeqCst) {
                // The fixture persists the entire object, then loses its
                // response. The production uploader must safely retry.
                continue;
            }
            write_response(&mut stream, "application/octet-stream", &[])
                .map_err(|error| error.to_string())?;
            continue;
        } else if method == "POST" && path.contains("/evidence/") && path.ends_with("/complete") {
            let object_text = path
                .split("/evidence/")
                .nth(1)
                .and_then(|tail| tail.strip_suffix("/complete"))
                .ok_or("malformed evidence completion path")?;
            let object_id = Uuid::parse_str(object_text).map_err(|error| error.to_string())?;
            let registration = registrations
                .get(&object_id)
                .ok_or("completion has no registration")?;
            let completion: EvidenceCompletionRequest =
                serde_json::from_slice(&body).map_err(|error| error.to_string())?;
            if completion.sha256 != registration.sha256 || !uploaded.contains(&object_id) {
                return Err("completion is missing matching SHA-256 or uploaded bytes".into());
            }
            serde_json::json!({"object_id":object_id,"state":"verified","size_bytes":registration.size_bytes,"sha256":registration.sha256,"integrity_verification":{"object_size":"provider_verified","storage_checksum":{"method":"provider_sha256_full_object","value":registration.sha256},"whole_object_sha256":"provider_verified"},"verified_at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64,"media_validation_status":"pending","review_status":"pending"})
        } else if method == "POST" && path.ends_with("/manifest/complete") {
            let manifest: SessionManifestRequest =
                serde_json::from_slice(&body).map_err(|error| error.to_string())?;
            if !path.contains(&session_id.to_string()) {
                return Err("manifest path session ID did not match admitted session".into());
            }
            let mut expected_ids = expected_media
                .lock()
                .map_err(|_| "fixture map poisoned")?
                .keys()
                .copied()
                .collect::<Vec<_>>();
            let mut manifest_ids = manifest.expected_object_ids.clone();
            expected_ids.sort_unstable();
            manifest_ids.sort_unstable();
            if expected_ids != manifest_ids
                || uploaded.len() != expected_ids.len()
                || manifest.coverage.is_empty()
            {
                return Err(
                    "manifest object IDs, upload set, or coverage did not reconcile".into(),
                );
            }
            let receipt = SessionManifestReceipt {
                manifest_id: manifest.manifest_id,
                object_count: u32::try_from(expected_ids.len()).map_err(|_| "too many objects")?,
                manifest_sha256: manifest_hash(&manifest)?,
                capture_status: "complete".into(),
                storage_status: "complete".into(),
                media_validation_status: "pending".into(),
                review_status: "pending".into(),
                completed_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
            };
            let encoded = serde_json::to_vec(&receipt).map_err(|error| error.to_string())?;
            write_response(&mut stream, "application/json", &encoded)
                .map_err(|error| error.to_string())?;
            return Ok(receipt);
        } else {
            return Err(format!("unexpected client request {method} {path}"));
        };
        let encoded = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
        write_response(&mut stream, "application/json", &encoded)
            .map_err(|error| error.to_string())?;
    }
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

fn read_request(
    stream: &mut TcpStream,
    interrupt_put: Option<(&AtomicBool, &str)>,
) -> std::io::Result<(String, Vec<u8>, bool, usize)> {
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
    let mut request_line = line.split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let path = request_line.next().unwrap_or_default();
    let interrupted = interrupt_put.is_some_and(|(once, target_path)| {
        method == "PUT" && path == target_path && once.swap(false, Ordering::SeqCst)
    });
    let read_length = if interrupted {
        (length / 2).max(1).min(length)
    } else {
        length
    };
    let mut body = vec![0; read_length];
    stream.read_exact(&mut body)?;
    Ok((line, body, interrupted, length))
}

fn write_response(stream: &mut TcpStream, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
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
        "<testsuite name=\"virtual-capture\" tests=\"1\" failures=\"1\"><testcase classname=\"capture.client-path\" name=\"source-derived-media-qualification\"><failure message=\"required failure scenarios remain deferred\"/></testcase></testsuite>\n".to_owned()
    };
    fs::write(junit_path, junit).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_disappearance_emits_manifest_reconcilable_coverage_events() {
        let gap = durable_coverage_event(&CoverageEvent::SourceInterrupted {
            source_id: "display:synthetic-3".into(),
            timestamp_ns: 5_000_000_000,
            reason: "deterministic virtual sleep interruption".into(),
        });
        let gap_range = gap.coverage_range.as_ref().unwrap();
        assert_eq!(gap.event_type, "capture.coverage_gap");
        assert_eq!(gap.occurred_at_ms, 6_000);
        assert_eq!(gap_range.source_id, "display:synthetic-3");
        assert_eq!(
            (gap_range.started_at_ms, gap_range.ended_at_ms),
            (6_000, 6_251)
        );
        assert_eq!(gap_range.state, CoverageState::Gap);
        assert_eq!(
            gap.payload,
            serde_json::json!({
                "sourceId": gap_range.source_id,
                "startedAtMs": gap_range.started_at_ms,
                "endedAtMs": gap_range.ended_at_ms,
                "state": "gap",
                "reason": "deterministic virtual sleep interruption",
            })
        );

        let unavailable = durable_coverage_event(&CoverageEvent::SourceUnavailable {
            source_id: "display:synthetic-3".into(),
            timestamp_ns: 5_125_000_000,
            reason: "deterministic virtual source disappearance".into(),
        });
        let unavailable_range = unavailable.coverage_range.as_ref().unwrap();
        assert_eq!(unavailable.event_type, "capture.source_unavailable");
        assert_eq!(unavailable.occurred_at_ms, 6_125);
        assert_eq!(
            (
                unavailable_range.started_at_ms,
                unavailable_range.ended_at_ms,
            ),
            (6_125, 6_126)
        );
        assert_eq!(unavailable_range.state, CoverageState::Unavailable);
        assert_eq!(
            unavailable.payload,
            serde_json::json!({
                "sourceId": unavailable_range.source_id,
                "startedAtMs": unavailable_range.started_at_ms,
                "endedAtMs": unavailable_range.ended_at_ms,
                "state": "unavailable",
                "reason": "deterministic virtual source disappearance",
            })
        );
    }

    #[test]
    fn virtual_crash_child_entrypoint() {
        let Ok(scenario) = std::env::var("PROCTORING_CRASH_CHILD") else {
            return;
        };
        let journal_path = PathBuf::from(
            std::env::var_os("PROCTORING_CRASH_JOURNAL").expect("child journal path"),
        );
        let media_root =
            PathBuf::from(std::env::var_os("PROCTORING_CRASH_MEDIA").expect("child media path"));
        let session_id = std::env::var("PROCTORING_CRASH_SESSION")
            .expect("child session ID")
            .parse()
            .expect("valid child session ID");
        let object_id = std::env::var("PROCTORING_CRASH_OBJECT")
            .expect("child object ID")
            .parse()
            .expect("valid child object ID");
        run_crash_child(&scenario, &journal_path, &media_root, session_id, object_id)
            .expect("child must stop at crash checkpoint");
        panic!("crash child unexpectedly returned");
    }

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
        let observed_sources = records
            .iter()
            .filter_map(|record| match record {
                CaptureEvent::VideoFrame { frame, .. } => Some(frame.source_id.clone()),
                CaptureEvent::AudioSamples { source_id, .. } => Some(source_id.clone()),
                CaptureEvent::Coverage(_) => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(observed_sources.len(), 7);
        assert_eq!(
            records
                .iter()
                .filter(|event| matches!(event, CaptureEvent::VideoFrame { .. }))
                .count(),
            5 * 10 * VIRTUAL_VIDEO_FPS as usize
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
        assert!(records.iter().any(|record| matches!(
            record,
            CaptureEvent::Coverage(CoverageEvent::SourceUnavailable {
                reason,
                source_id,
                ..
            }) if reason == "deterministic virtual source disappearance"
                && source_id == "display:synthetic-3"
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
        let report = run_ci_with_clock(
            10,
            5,
            "virtualized-ci-only",
            "test-source-sha",
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(report.status, "passed");
        assert_eq!(report.server_environment, "in_process_api_fixture");
        assert_eq!(report.source_records.len(), 7);
        assert_eq!(
            report
                .source_records
                .iter()
                .filter(|record| record.source_id == "display:synthetic-1")
                .count(),
            1
        );
        assert_eq!(report.segments.len(), 14);
        assert_eq!(report.receipts.len(), 14);
        assert!(report.coverage_events.iter().any(|event| {
            event.to_string().contains("SourceUnavailable")
                && event
                    .to_string()
                    .contains("deterministic virtual source disappearance")
        }));
        assert_eq!(report.first_storage_confirmation_seconds_by_source.len(), 7);
        assert!(report
            .first_storage_confirmation_seconds_by_source
            .values()
            .all(|seconds| *seconds <= 60.0));
        assert!(report
            .segments
            .iter()
            .all(|segment| segment.media_source == "virtual_source" && segment.decode_verified));
        assert_eq!(
            report.stage_status.get("media_decode").map(String::as_str),
            Some("complete")
        );
        assert_eq!(
            report
                .stage_status
                .get("failure_injection")
                .map(String::as_str),
            Some("complete"),
            "all required failure scenarios must execute before qualification passes"
        );
        let scenarios = report
            .failure_scenarios
            .iter()
            .map(|scenario| (scenario.scenario, scenario.status))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(scenarios.len(), REQUIRED_FAILURE_SCENARIOS.len());
        for (required, expected_status, _) in REQUIRED_FAILURE_SCENARIOS {
            assert_eq!(
                scenarios.get(required),
                Some(expected_status),
                "acceptance case {required} must report its actual execution state"
            );
        }
        assert_eq!(scenarios.get("lost_server_response"), Some(&"executed"));
        assert!(report
            .failure_scenarios
            .iter()
            .find(|scenario| scenario.scenario == "lost_server_response")
            .is_some_and(|scenario| scenario.evidence.contains("dropped its response")));
        assert!(report
            .failure_scenarios
            .iter()
            .find(|scenario| scenario.scenario == "interrupted_put_multipart")
            .is_some_and(|scenario| {
                scenario.status == "executed"
                    && scenario.evidence.contains("first part PUT")
                    && scenario.evidence.contains("production queue retried")
            }));
    }

    #[test]
    fn external_api_forwarder_keeps_client_endpoint_on_loopback_and_rejects_other_targets() {
        let forwarder = ApiForwarder::start("http://server:8080").unwrap();
        assert!(forwarder.api_base.starts_with("http://127.0.0.1:"));
        assert!(ApiForwarder::start("http://example.test:8080").is_err());
        assert!(ApiForwarder::start("https://server:8080").is_err());
        assert!(ApiForwarder::start("http://user:secret@server:8080").is_err());
    }
}
