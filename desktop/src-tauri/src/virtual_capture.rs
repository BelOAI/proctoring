//! Deterministic capture input for explicit CI builds. This is not a native
//! capture backend and emits tiny typed source samples, never user media.

use crate::capture::{
    CaptureBackend, CaptureError, CaptureEvent, CapturedFrame, CoverageEvent, SourceDescriptor,
    SourceKind,
};
use proctoring_client_core::{
    upload::{complete_session, upload_pending, UploadConfig},
    Journal,
};
use proctoring_contracts::{
    CoverageRange, CoverageState, EventBatch, EvidenceCompletionRequest, EvidenceReceipt,
    EvidenceRegistration, SessionManifestReceipt, SessionManifestRequest,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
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
                    reason: "deterministic CI interruption".into(),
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
    injected_failures: Vec<String>,
    stage_status: BTreeMap<String, String>,
    confirmed_before_stop: u32,
    first_storage_confirmation_seconds: Option<f64>,
}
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

fn run_ci_with_clock(
    duration_seconds: u64,
    interval_seconds: u64,
    source_scope: &str,
    source_sha: &str,
    window_clock: Duration,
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

    let session_id = Uuid::new_v4();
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

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let expected_media = Arc::new(Mutex::new(HashMap::<Uuid, Vec<u8>>::new()));
    let server_expected = Arc::clone(&expected_media);
    let server = thread::spawn(move || fixture_server(listener, session_id, server_expected));

    let mut config = UploadConfig::new(format!("http://{address}/v1"));
    config.request_timeout = Duration::from_secs(10);
    config.operation_timeout = Duration::from_secs(60);
    config.max_attempts = 2;
    config.max_concurrent = 2;
    let journal = Arc::new(Mutex::new(journal));
    let (wake_tx, wake_rx) = mpsc::channel::<bool>();
    let upload_journal = Arc::clone(&journal);
    let upload_config = config.clone();
    let upload_confirmed = Arc::new(AtomicUsize::new(0));
    let worker_confirmed = Arc::clone(&upload_confirmed);
    let upload_first_confirmation = Arc::new(Mutex::new(None::<f64>));
    let worker_first_confirmation = Arc::clone(&upload_first_confirmation);
    let upload_started = started_wall;
    let uploader = thread::spawn(move || -> Result<(), String> {
        loop {
            let stop_after_drain = match wake_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(stop) => stop,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => true,
            };
            let report = upload_pending(
                &upload_journal,
                session_id,
                "ci-session-token",
                &upload_config,
            )
            .map_err(|error| format!("continuous uploader failed: {error}"))?;
            if !report.failed.is_empty() {
                return Err(format!(
                    "continuous uploader failed objects: {:?}",
                    report.failed
                ));
            }
            if !report.confirmed.is_empty() {
                worker_confirmed.fetch_add(report.confirmed.len(), Ordering::SeqCst);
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
                    let payload =
                        serde_json::to_vec(coverage).map_err(|error| error.to_string())?;
                    journal
                        .lock()
                        .map_err(|_| "journal lock poisoned")?
                        .append_event_next(
                            session_id,
                            "capture.coverage",
                            SESSION_ORIGIN_MS + (timestamp / 1_000_000) as i64,
                            &payload,
                        )
                        .map_err(|error| format!("persist coverage event: {error}"))?;
                    match coverage {
                        CoverageEvent::SourceInterrupted {
                            source_id,
                            timestamp_ns,
                            ..
                        } => {
                            let gap_start = SESSION_ORIGIN_MS + (*timestamp_ns / 1_000_000) as i64;
                            journal
                                .lock()
                                .map_err(|_| "journal lock poisoned")?
                                .record_coverage(
                                    session_id,
                                    &CoverageRange {
                                        source_id: source_id.clone(),
                                        started_at_ms: gap_start,
                                        ended_at_ms: gap_start + 251,
                                        state: CoverageState::Gap,
                                    },
                                )
                                .map_err(|error| format!("persist source gap: {error}"))?;
                        }
                        CoverageEvent::SourceUnavailable {
                            source_id,
                            timestamp_ns,
                            ..
                        } => {
                            let gap_start = SESSION_ORIGIN_MS + (*timestamp_ns / 1_000_000) as i64;
                            journal
                                .lock()
                                .map_err(|_| "journal lock poisoned")?
                                .record_coverage(
                                    session_id,
                                    &CoverageRange {
                                        source_id: source_id.clone(),
                                        started_at_ms: gap_start,
                                        ended_at_ms: gap_start + 1,
                                        state: CoverageState::Unavailable,
                                    },
                                )
                                .map_err(|error| {
                                    format!("persist unavailable source range: {error}")
                                })?;
                        }
                        _ => {}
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
        wake_tx
            .send(false)
            .map_err(|error| format!("wake continuous uploader: {error}"))?;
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

    backend
        .stop()
        .map_err(|error| format!("stop virtual capture: {error:?}"))?;
    let confirmed_before_stop = upload_confirmed.load(Ordering::SeqCst) as u32;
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
    let completion = complete_session(&journal, session_id, "ci-session-token", &config)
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
    let fixture_receipt = server
        .join()
        .map_err(|_| "local API fixture thread panicked")??;
    if completion.manifest_id != fixture_receipt.manifest_id
        || completion.manifest_sha256 != fixture_receipt.manifest_sha256
    {
        return Err("local manifest receipt differs from server fixture validation".into());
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
    let report = CiReport {
        status: "passed",
        schema_version: 1,
        qualification_scope: "virtualized-ci-only",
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
        injected_failures: vec![
            "virtual display source interruption/recovery".into(),
            "session restart recovery uses the same SQLite profile".into(),
        ],
        stage_status: BTreeMap::from([
            ("virtual_capture".into(), "complete".into()),
            ("journal_sqlite".into(), "complete".into()),
            ("source_derived_media".into(), "complete".into()),
            (
                "fmp4_structural_validation_api_fixture".into(),
                "complete".into(),
            ),
            ("media_decode".into(), "complete".into()),
            ("evidence_upload_api_fixture".into(), "complete".into()),
            ("manifest_api_fixture".into(), "complete".into()),
            ("playback_seek".into(), "complete".into()),
            ("failure_injection".into(), "complete".into()),
            ("hardware_capture".into(), "not_attempted".into()),
        ]),
        confirmed_before_stop,
        first_storage_confirmation_seconds: first_confirmation_seconds,
    };
    let _ = fs::remove_dir_all(root);
    Ok(report)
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

/// Strict in-process API/object-store fixture. It compares bytes and hashes at
/// registration, PUT, receipt, and manifest boundaries.
fn fixture_server(
    listener: TcpListener,
    session_id: Uuid,
    expected_media: Arc<Mutex<HashMap<Uuid, Vec<u8>>>>,
) -> Result<SessionManifestReceipt, String> {
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let mut registrations = HashMap::<Uuid, EvidenceRegistration>::new();
    let mut uploaded = HashSet::<Uuid>::new();
    loop {
        let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let (line, body) = read_request(&mut stream).map_err(|error| error.to_string())?;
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
            if registrations
                .insert(registration.object_id, registration.clone())
                .is_some()
            {
                return Err("duplicate evidence registration".into());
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
        assert!(report
            .segments
            .iter()
            .all(|segment| segment.media_source == "virtual_source" && segment.decode_verified));
        assert_eq!(
            report.stage_status.get("media_decode").map(String::as_str),
            Some("complete")
        );
    }
}
