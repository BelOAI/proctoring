//! Linux raw-capture consumer and local MP4 segment finalizer.
//!
//! This module is deliberately separate from the portal adapter. It consumes
//! bounded PipeWire events and runs one FFmpeg process per source. FFmpeg must
//! be supplied by the packaged application and provide `libx264` and AAC; the
//! toolkit currently does not package or qualify that runtime. If it is absent,
//! capture is reported unavailable and no raw bytes are mislabeled as media.

use proctoring_client_core::Journal;
use proctoring_contracts::{CoverageRange, CoverageState};
use proctoring_linux_capture::{AudioMessage, AudioRole, VideoEvent, VideoFrame};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SEGMENT_NS: u64 = 30_000_000_000;
const VIDEO_FPS: u64 = 30;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8_192;
const MAX_ENCODERS: usize = 8;
const FINISH_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxRecorderStatus {
    pub state: String,
    pub muxer: String,
    pub session_id: Option<String>,
    pub finalized_segments: u64,
    pub coverage_records: u64,
    pub last_error: Option<String>,
}

impl Default for LinuxRecorderStatus {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            muxer: "unavailable".into(),
            session_id: None,
            finalized_segments: 0,
            coverage_records: 0,
            last_error: None,
        }
    }
}

/// A bounded-in-memory recorder for one admitted session. Callers feed events
/// directly from `linux_capture::try_recv_*`; the native queues remain the
/// acquisition bound. Each source is encoded independently into an MP4 track,
/// with segment metadata aligned to the shared monotonic clock.
pub struct LinuxEvidenceRecorder {
    session_id: Uuid,
    origin_ns: u64,
    deadline_unix: i64,
    root: PathBuf,
    ffmpeg: PathBuf,
    journal: Arc<Mutex<Journal>>,
    writers: HashMap<String, SegmentWriter>,
    next_indices: HashMap<String, u64>,
    last_timestamps: HashMap<String, u64>,
    known_sources: HashSet<String>,
    status: LinuxRecorderStatus,
    terminal_event_emitted: bool,
}

impl LinuxEvidenceRecorder {
    /// Reconcile finalized staged media before requesting new capture
    /// permissions, then return the next monotonic session timeline offset.
    pub fn reconcile_session_staging(
        session_id: Uuid,
        deadline_unix: i64,
        evidence_root: &Path,
        journal: &Arc<Mutex<Journal>>,
    ) -> Result<u64, String> {
        let session_root = evidence_root
            .join("native-capture")
            .join(session_id.to_string());
        fs::create_dir_all(&session_root)
            .map_err(|error| format!("could not create Linux evidence directory: {error}"))?;
        let root = fs::canonicalize(&session_root)
            .map_err(|error| format!("could not resolve Linux evidence directory: {error}"))?;
        recover_finalized_segments(session_id, deadline_unix, &root, journal)?;
        if contains_staged_evidence(&root)? {
            return Err("Linux evidence staging contains an incomplete or ambiguous artifact; files were preserved and capture was not restarted".into());
        }
        let journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let coverage_end = journal
            .coverage_ranges(session_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|range| range.ended_at_ms)
            .max()
            .unwrap_or(0);
        let event_end = journal
            .latest_event_time_ms(session_id)
            .map_err(|error| error.to_string())?;
        let latest_ms = coverage_end.max(event_end).max(0) as u64;
        Ok(latest_ms.saturating_mul(1_000_000))
    }

    pub fn new(
        session_id: Uuid,
        origin_ns: u64,
        deadline_unix: i64,
        evidence_root: PathBuf,
        journal: Arc<Mutex<Journal>>,
    ) -> Result<Self, String> {
        if unix_seconds()? >= deadline_unix {
            return Err("Linux recording deadline has passed".into());
        }
        {
            let journal_guard = journal
                .lock()
                .map_err(|_| "local journal lock unavailable")?;
            let session = journal_guard
                .local_sessions()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|session| session.id == session_id.to_string())
                .ok_or_else(|| {
                    "Linux capture session is not present in the local journal".to_owned()
                })?;
            if session.status != "admitted" {
                return Err("Linux capture can start only for an admitted session".into());
            }
            if session.recording_deadline != deadline_unix {
                return Err("Linux recording deadline does not match the admitted session".into());
            }
        }
        let session_root = evidence_root
            .join("native-capture")
            .join(session_id.to_string());
        fs::create_dir_all(&session_root)
            .map_err(|error| format!("could not create Linux evidence directory: {error}"))?;
        let root = fs::canonicalize(&session_root)
            .map_err(|error| format!("could not resolve Linux evidence directory: {error}"))?;
        let _ =
            Self::reconcile_session_staging(session_id, deadline_unix, &evidence_root, &journal)?;
        let mut next_indices = HashMap::new();
        let existing_segments = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .session_segments(session_id)
            .map_err(|error| error.to_string())?;
        for segment in &existing_segments {
            let next = segment.registration.segment_index.saturating_add(1);
            next_indices
                .entry(segment.registration.source_id.clone())
                .and_modify(|index: &mut u64| *index = (*index).max(next))
                .or_insert(next);
        }
        let ffmpeg = locate_ffmpeg()?;
        verify_ffmpeg(&ffmpeg)?;
        let mut status = LinuxRecorderStatus {
            state: "recording".into(),
            muxer: "ffmpeg-libx264-aac-unqualified".into(),
            session_id: Some(session_id.to_string()),
            finalized_segments: existing_segments.len() as u64,
            ..LinuxRecorderStatus::default()
        };
        status.coverage_records = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .coverage_ranges(session_id)
            .map_err(|error| error.to_string())?
            .len() as u64;
        Ok(Self {
            session_id,
            origin_ns,
            deadline_unix,
            root,
            ffmpeg,
            journal,
            writers: HashMap::new(),
            next_indices,
            last_timestamps: HashMap::new(),
            known_sources: HashSet::new(),
            terminal_event_emitted: false,
            status,
        })
    }

    pub fn status(&self) -> LinuxRecorderStatus {
        self.status.clone()
    }

    /// Poll deadline handling even when no capture events arrive. A true result
    /// means the recorder finalized its active segments; the caller must stop
    /// the portal and audio capture streams immediately afterward.
    pub fn tick(&mut self) -> Result<bool, String> {
        self.check_deadline()
    }

    /// Persist coverage for bounded-queue data that could not be consumed
    /// after shutdown/deadline. This intentionally bypasses the admission-time
    /// guard so the loss itself remains auditable.
    pub fn note_unavailable(
        &mut self,
        source_id: &str,
        timestamp_ns: u64,
        reason: &str,
    ) -> Result<(), String> {
        self.record_point(source_id, timestamp_ns, CoverageState::Unavailable, reason)
    }

    /// Append admission of the actual portal-selected displays and explicitly
    /// selected audio sources before the caller reports recording started.
    pub fn mark_started(
        &mut self,
        audio: &[(String, AudioRole)],
        display_source_ids: &[String],
        started_at_ns: u64,
    ) -> Result<(), String> {
        let mut sources = display_source_ids.to_vec();
        sources.extend(
            audio
                .iter()
                .map(|(device_id, role)| audio_source_id(device_id, *role)),
        );
        sources.sort();
        sources.dedup();
        let payload = serde_json::json!({
            "sessionId": self.session_id,
            "startedAtMs": self.to_ms(started_at_ns),
            "sources": sources,
            "recordingDeadline": self.deadline_unix,
            "segmentDurationSeconds": SEGMENT_NS / 1_000_000_000,
            "muxer": self.status.muxer,
        });
        let encoded = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        self.journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .append_event_next(
                self.session_id,
                "capture.started",
                self.to_ms(started_at_ns),
                &encoded,
            )
            .map_err(|error| {
                format!("could not append durable Linux capture.started event: {error}")
            })?;
        Ok(())
    }

    /// Feed one PipeWire event. Any malformed or unsupported frame becomes an
    /// explicit unavailable range; it is never silently dropped as evidence.
    pub fn push_video(&mut self, event: VideoEvent) -> Result<(), String> {
        if self.check_deadline()? {
            return Err("Linux recording deadline reached".into());
        }
        match event {
            VideoEvent::Frame(frame) => self.push_frame(frame),
            VideoEvent::SourceInterrupted {
                source_id,
                timestamp_ns,
                reason,
            } => {
                self.known_sources.insert(source_id.clone());
                self.close_source(&source_id)?;
                let start = self
                    .last_timestamps
                    .get(&source_id)
                    .copied()
                    .unwrap_or(timestamp_ns);
                self.record_range(&source_id, start, timestamp_ns, CoverageState::Gap, &reason)
            }
            VideoEvent::SourceUnavailable { source_id, reason } => {
                self.known_sources.insert(source_id.clone());
                let at = self
                    .last_timestamps
                    .get(&source_id)
                    .copied()
                    .unwrap_or(self.origin_ns);
                self.close_source(&source_id)?;
                self.record_point(&source_id, at, CoverageState::Unavailable, &reason)
            }
            VideoEvent::SourceRecovered {
                source_id,
                timestamp_ns,
            } => {
                self.known_sources.insert(source_id.clone());
                let start = self
                    .last_timestamps
                    .get(&source_id)
                    .copied()
                    .unwrap_or(timestamp_ns);
                self.record_range(
                    &source_id,
                    start,
                    timestamp_ns,
                    CoverageState::Gap,
                    "PipeWire source recovered after interruption",
                )
            }
            VideoEvent::WorkerStopped { reason } => {
                let sources = self.known_sources.iter().cloned().collect::<Vec<_>>();
                for source in sources {
                    self.close_source(&source)?;
                    let at = self
                        .last_timestamps
                        .get(&source)
                        .copied()
                        .unwrap_or(self.origin_ns);
                    self.record_point(&source, at, CoverageState::Unavailable, &reason)?;
                }
                self.status.last_error = Some(format!("PipeWire worker stopped: {reason}"));
                Ok(())
            }
            VideoEvent::SourceStarted { source_id, .. } => {
                self.known_sources.insert(source_id);
                Ok(())
            }
            VideoEvent::Topology { streams } => {
                for stream in streams {
                    self.known_sources
                        .insert(stream.pipewire_serial.map_or_else(
                            || format!("display-node:{}", stream.node_id),
                            |serial| format!("display:{serial}"),
                        ));
                }
                Ok(())
            }
        }
    }

    /// Feed one bounded CPAL audio packet. `source_id` is the explicitly
    /// selected input device identifier, not a label-derived role guess.
    pub fn push_audio(&mut self, source_id: &str, message: AudioMessage) -> Result<(), String> {
        if self.check_deadline()? {
            return Err("Linux recording deadline reached".into());
        }
        match message {
            AudioMessage::Samples {
                role,
                timestamp_ns,
                sample_rate,
                channels,
                samples_f32,
            } => {
                if sample_rate == 0
                    || channels == 0
                    || samples_f32.is_empty()
                    || samples_f32.len() % usize::from(channels) != 0
                {
                    return self.record_point(
                        source_id,
                        timestamp_ns,
                        CoverageState::Unavailable,
                        "audio packet has invalid rate, channel count, or sample alignment",
                    );
                }
                let source = audio_source_id(source_id, role);
                self.known_sources.insert(source.clone());
                let packet_frames = (samples_f32.len() / usize::from(channels)) as u64;
                let packet_duration_ns =
                    packet_frames.saturating_mul(1_000_000_000) / u64::from(sample_rate);
                if let Some(writer) = self.writers.get(&source) {
                    let expected = writer.last_timestamp_ns;
                    let delta = timestamp_ns.abs_diff(expected);
                    if delta > 80_000_000 {
                        if timestamp_ns < expected {
                            return self.record_point(
                                &source,
                                timestamp_ns,
                                CoverageState::Unavailable,
                                "audio packet arrived out of timeline order",
                            );
                        }
                        self.close_source(&source)?;
                        self.record_range(
                            &source,
                            expected,
                            timestamp_ns,
                            CoverageState::Gap,
                            "audio packet timestamp discontinuity",
                        )?;
                    }
                }
                self.rotate_if_needed(&source, timestamp_ns)?;
                if !self.writers.contains_key(&source) {
                    self.open_source(
                        &source,
                        timestamp_ns,
                        MediaKind::Audio {
                            sample_rate,
                            channels,
                        },
                    )?;
                }
                let format_changed = self.writers.get(&source).is_some_and(|writer| {
                    !matches!(writer.kind, MediaKind::Audio { sample_rate: rate, channels: count }
                        if rate == sample_rate && count == channels)
                });
                if format_changed {
                    self.close_source(&source)?;
                    self.open_source(
                        &source,
                        timestamp_ns,
                        MediaKind::Audio {
                            sample_rate,
                            channels,
                        },
                    )?;
                }
                let writer = self.writers.get_mut(&source).expect("audio writer exists");
                let mut bytes = Vec::with_capacity(samples_f32.len().saturating_mul(4));
                for sample in samples_f32 {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
                if let Err(error) = writer.write(&bytes) {
                    self.fail_source(&source, timestamp_ns, &error.to_string());
                    return Err(error.to_string());
                }
                writer.last_timestamp_ns = timestamp_ns.saturating_add(packet_duration_ns);
                writer.units_written = writer.units_written.saturating_add(1);
                self.last_timestamps
                    .insert(source, timestamp_ns.saturating_add(packet_duration_ns));
                Ok(())
            }
            AudioMessage::Discontinuity {
                role,
                timestamp_ns,
                reason,
            } => {
                let source = audio_source_id(source_id, role);
                self.close_source(&source)?;
                let start = self
                    .last_timestamps
                    .get(&source)
                    .copied()
                    .unwrap_or(timestamp_ns);
                self.record_range(&source, start, timestamp_ns, CoverageState::Gap, &reason)
            }
        }
    }

    /// Finalize all complete segments and retain failed/pending files for
    /// forensic recovery. This does not complete the session upload manifest.
    pub fn stop(&mut self) -> Result<LinuxRecorderStatus, String> {
        let sources = self.writers.keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for source in sources {
            if let Err(error) = self.close_source(&source) {
                first_error.get_or_insert(error);
            }
        }
        if self.status.state != "deadline_reached" {
            self.status.state = if self.status.last_error.is_some() {
                "failed"
            } else {
                "stopped"
            }
            .into();
        }
        self.emit_terminal_event(
            "capture.stopped",
            serde_json::json!({
                "state": self.status.state.as_str(),
                "finalizedSegments": self.status.finalized_segments,
                "error": self.status.last_error.as_deref(),
            }),
        )?;
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(self.status())
    }

    fn push_frame(&mut self, frame: VideoFrame) -> Result<(), String> {
        if frame.timestamp_ns < self.origin_ns {
            return self.record_point(
                &frame.source_id,
                frame.timestamp_ns,
                CoverageState::Unavailable,
                "PipeWire frame timestamp precedes session clock origin",
            );
        }
        if frame.dropped_before > 0 {
            let start = self
                .last_timestamps
                .get(&frame.source_id)
                .copied()
                .unwrap_or_else(|| {
                    frame.timestamp_ns.saturating_sub(
                        frame
                            .dropped_before
                            .saturating_mul(1_000_000_000 / VIDEO_FPS),
                    )
                });
            self.record_range(
                &frame.source_id,
                start,
                frame.timestamp_ns,
                CoverageState::Gap,
                &format!(
                    "PipeWire dropped {} frame(s) in bounded queue",
                    frame.dropped_before
                ),
            )?;
        }
        let (pixel_format, packed_row_bytes) =
            match raw_pixel_format(&frame.pixel_format, frame.width) {
                Some(format) => format,
                None => {
                    return self.record_point(
                        &frame.source_id,
                        frame.timestamp_ns,
                        CoverageState::Unavailable,
                        &format!("unsupported PipeWire pixel format {}", frame.pixel_format),
                    );
                }
            };
        if frame.width == 0
            || frame.height == 0
            || frame.width > MAX_DIMENSION
            || frame.height > MAX_DIMENSION
            || frame.row_stride <= 0
        {
            return self.record_point(
                &frame.source_id,
                frame.timestamp_ns,
                CoverageState::Unavailable,
                "video dimensions or row stride are outside supported bounds",
            );
        }
        let stride = frame.row_stride as usize;
        let required = stride.checked_mul(frame.height as usize);
        if stride < packed_row_bytes
            || required.is_none_or(|size| size > MAX_FRAME_BYTES)
            || frame.pixels.len() < required.unwrap_or(usize::MAX)
        {
            return self.record_point(
                &frame.source_id,
                frame.timestamp_ns,
                CoverageState::Unavailable,
                "PipeWire frame payload does not match bounded dimensions and stride",
            );
        }
        self.rotate_if_needed(&frame.source_id, frame.timestamp_ns)?;
        if !self.writers.contains_key(&frame.source_id) {
            self.open_source(
                &frame.source_id,
                frame.timestamp_ns,
                MediaKind::Video {
                    width: frame.width,
                    height: frame.height,
                    pixel_format,
                },
            )?;
        }
        let format_changed = self.writers.get(&frame.source_id).is_some_and(|writer| {
            !matches!(writer.kind, MediaKind::Video { width, height, .. }
                if width == frame.width && height == frame.height)
        });
        if format_changed {
            self.close_source(&frame.source_id)?;
            self.open_source(
                &frame.source_id,
                frame.timestamp_ns,
                MediaKind::Video {
                    width: frame.width,
                    height: frame.height,
                    pixel_format,
                },
            )?;
        }
        let row_bytes = packed_row_bytes;
        let mut packed = Vec::with_capacity(row_bytes.saturating_mul(frame.height as usize));
        for row in frame
            .pixels
            .chunks_exact(stride)
            .take(frame.height as usize)
        {
            packed.extend_from_slice(&row[..row_bytes]);
        }
        // FFmpeg's rawvideo demuxer assigns fixed-rate timestamps. Duplicate
        // the previous frame to the shared monotonic slot, or leave missing
        // intervals as gaps; never shift the source's later timestamps earlier.
        let (units_written, first_timestamp_ns, last_timestamp_ns, previous) = {
            let writer = self
                .writers
                .get(&frame.source_id)
                .expect("video writer exists");
            (
                writer.units_written,
                writer.first_timestamp_ns,
                writer.last_timestamp_ns,
                writer.last_frame.clone(),
            )
        };
        if units_written > 0 {
            let elapsed = frame.timestamp_ns.saturating_sub(first_timestamp_ns);
            let target = elapsed
                .saturating_mul(VIDEO_FPS)
                .saturating_add(500_000_000)
                / 1_000_000_000;
            if target > units_written.saturating_add(90) {
                self.record_range(
                    &frame.source_id,
                    last_timestamp_ns,
                    frame.timestamp_ns,
                    CoverageState::Gap,
                    "video timestamp gap exceeded 3 seconds",
                )?;
                self.close_source(&frame.source_id)?;
                self.open_source(
                    &frame.source_id,
                    frame.timestamp_ns,
                    MediaKind::Video {
                        width: frame.width,
                        height: frame.height,
                        pixel_format,
                    },
                )?;
            } else if target < units_written {
                self.last_timestamps
                    .insert(frame.source_id, frame.timestamp_ns);
                return Ok(());
            } else if target > units_written {
                if let Some(previous) = previous {
                    let writer = self
                        .writers
                        .get_mut(&frame.source_id)
                        .expect("video writer exists");
                    for _ in units_written..target {
                        if let Err(error) = writer.write(&previous) {
                            let reason = error.to_string();
                            self.fail_source(&frame.source_id, frame.timestamp_ns, &reason);
                            return Err(reason);
                        }
                    }
                    writer.units_written = target;
                }
            }
        }
        let writer = self
            .writers
            .get_mut(&frame.source_id)
            .expect("video writer exists");
        if let Err(error) = writer.write(&packed) {
            self.fail_source(&frame.source_id, frame.timestamp_ns, &error.to_string());
            return Err(error.to_string());
        }
        writer.last_frame = Some(packed);
        writer.last_timestamp_ns = frame.timestamp_ns;
        writer.units_written = writer.units_written.saturating_add(1);
        self.last_timestamps
            .insert(frame.source_id, frame.timestamp_ns);
        Ok(())
    }

    fn rotate_if_needed(&mut self, source: &str, timestamp_ns: u64) -> Result<(), String> {
        let due = self.writers.get(source).is_some_and(|writer| {
            timestamp_ns.saturating_sub(writer.first_timestamp_ns) >= SEGMENT_NS
        });
        if due {
            self.close_source(source)?;
        }
        Ok(())
    }

    fn new_segment(
        &self,
        source: &str,
        timestamp_ns: u64,
        kind: MediaKind,
    ) -> Result<SegmentWriter, String> {
        if self.writers.len() >= MAX_ENCODERS {
            return Err(format!(
                "Linux encoder concurrency limit ({MAX_ENCODERS}) reached"
            ));
        }
        let object_id = Uuid::new_v4();
        let pending = self.root.join(format!(".{object_id}.pending.mp4"));
        let final_path = self.root.join(format!("{object_id}.mp4"));
        let marker = self.root.join(format!(".{object_id}.pending.json"));
        let segment_index = *self.next_indices.get(source).unwrap_or(&0);
        let content_type = match kind {
            MediaKind::Video { .. } => "video/mp4",
            MediaKind::Audio { .. } => "audio/mp4",
        };
        write_recovery_marker(
            &marker,
            self.session_id,
            source,
            object_id,
            segment_index,
            timestamp_ns,
            self.deadline_unix,
            content_type,
        )?;
        let mut command = Command::new(&self.ffmpeg);
        command.args(["-hide_banner", "-loglevel", "error", "-y"]);
        match &kind {
            MediaKind::Video {
                width,
                height,
                pixel_format,
            } => {
                command.args(["-f", "rawvideo", "-pixel_format", *pixel_format]);
                command.arg("-video_size").arg(format!("{width}x{height}"));
                command.args([
                    "-framerate",
                    "30",
                    "-i",
                    "pipe:0",
                    "-an",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-vf",
                    "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                    "-pix_fmt",
                    "yuv420p",
                ]);
            }
            MediaKind::Audio {
                sample_rate,
                channels,
            } => {
                command
                    .args(["-f", "f32le", "-ar"])
                    .arg(sample_rate.to_string())
                    .arg("-ac")
                    .arg(channels.to_string())
                    .args(["-i", "pipe:0", "-vn", "-c:a", "aac", "-b:a", "128k"]);
            }
        }
        let child = match command
            .args(["-movflags", "+faststart", "-f", "mp4"])
            .arg(&pending)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                remove_unstarted_artifacts(&marker, &pending, &self.root).map_err(|cleanup| {
                    format!("FFmpeg start failed ({error}); artifact cleanup failed: {cleanup}")
                })?;
                return Err(format!("could not start FFmpeg segment encoder: {error}"));
            }
        };
        let child_stdin = match take_child_stdin(child) {
            Ok(child_stdin) => child_stdin,
            Err(error) => {
                remove_unstarted_artifacts(&marker, &pending, &self.root)
                    .map_err(|cleanup| format!("{error}; artifact cleanup failed: {cleanup}"))?;
                return Err(error);
            }
        };
        Ok(SegmentWriter {
            object_id,
            source_id: source.to_owned(),
            segment_index,
            first_timestamp_ns: timestamp_ns,
            last_timestamp_ns: timestamp_ns,
            kind,
            pending,
            final_path,
            marker,
            deadline_unix: self.deadline_unix,
            child: child_stdin.0,
            stdin: Some(child_stdin.1),
            units_written: 0,
            last_frame: None,
        })
    }

    fn open_source(
        &mut self,
        source: &str,
        timestamp_ns: u64,
        kind: MediaKind,
    ) -> Result<(), String> {
        match self.new_segment(source, timestamp_ns, kind) {
            Ok(writer) => {
                self.writers.insert(source.to_owned(), writer);
                Ok(())
            }
            Err(error) => {
                self.status.last_error = Some(error.clone());
                self.record_point(source, timestamp_ns, CoverageState::Unavailable, &error)?;
                Err(error)
            }
        }
    }

    fn close_source(&mut self, source: &str) -> Result<(), String> {
        let Some(writer) = self.writers.remove(source) else {
            return Ok(());
        };
        let index = writer.segment_index;
        let started = writer.first_timestamp_ns;
        let ended = writer.last_timestamp_ns.max(started.saturating_add(1));
        let result = finalize_writer(
            writer,
            self.session_id,
            self.origin_ns,
            &self.root,
            &self.journal,
        );
        match result {
            Ok(()) => {
                self.next_indices
                    .insert(source.to_owned(), index.saturating_add(1));
                self.status.finalized_segments = self.status.finalized_segments.saturating_add(1);
                self.record_range(
                    source,
                    started,
                    ended,
                    CoverageState::Captured,
                    "segment finalized and journaled",
                )
            }
            Err(error) => {
                self.status.last_error = Some(error.clone());
                self.record_point(source, ended, CoverageState::Unavailable, &error)?;
                Err(error)
            }
        }
    }

    fn fail_source(&mut self, source: &str, timestamp_ns: u64, reason: &str) {
        self.status.last_error = Some(reason.to_owned());
        self.writers.remove(source); // Drop kills the child and preserves pending files/marker.
        let _ = self.record_point(source, timestamp_ns, CoverageState::Unavailable, reason);
    }

    fn check_deadline(&mut self) -> Result<bool, String> {
        if unix_seconds()? < self.deadline_unix {
            return Ok(false);
        }
        self.status.state = "deadline_reached".into();
        let sources = self.writers.keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for source in sources {
            if let Err(error) = self.close_source(&source) {
                first_error.get_or_insert(error);
            }
        }
        self.emit_terminal_event(
            "capture.deadline_reached",
            serde_json::json!({
                "deadline": self.deadline_unix,
                "finalizedSegments": self.status.finalized_segments,
                "error": first_error.as_deref(),
            }),
        )?;
        if let Some(error) = first_error {
            self.status.last_error = Some(error.clone());
            return Err(error);
        }
        Ok(true)
    }

    fn record_point(
        &mut self,
        source: &str,
        at_ns: u64,
        state: CoverageState,
        reason: &str,
    ) -> Result<(), String> {
        self.record_range(source, at_ns, at_ns.saturating_add(1), state, reason)
    }

    fn record_range(
        &mut self,
        source: &str,
        start_ns: u64,
        end_ns: u64,
        state: CoverageState,
        reason: &str,
    ) -> Result<(), String> {
        let start = self.to_ms(start_ns);
        let end = self.to_ms(end_ns).max(start.saturating_add(1));
        let range = CoverageRange {
            source_id: source.to_owned(),
            started_at_ms: start,
            ended_at_ms: end,
            state,
        };
        self.journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .record_coverage(self.session_id, &range)
            .map_err(|error| format!("could not persist Linux coverage: {error}"))?;
        self.status.coverage_records = self.status.coverage_records.saturating_add(1);
        if !reason.is_empty() && range.state != CoverageState::Captured {
            self.status.last_error = Some(reason.to_owned());
            let (event_kind, state_name) = match &range.state {
                CoverageState::Gap => ("capture.coverage_gap", "gap"),
                CoverageState::Unavailable => ("capture.source_unavailable", "unavailable"),
                CoverageState::Captured => unreachable!(),
            };
            let payload = serde_json::json!({
                "sourceId": range.source_id,
                "startedAtMs": range.started_at_ms,
                "endedAtMs": range.ended_at_ms,
                "state": state_name,
                "reason": reason,
            });
            let encoded = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            self.journal
                .lock()
                .map_err(|_| "local journal lock unavailable")?
                .append_event_next(self.session_id, event_kind, range.started_at_ms, &encoded)
                .map_err(|error| {
                    format!("could not append sequenced Linux coverage event: {error}")
                })?;
        }
        Ok(())
    }

    fn emit_terminal_event(
        &mut self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<(), String> {
        if self.terminal_event_emitted {
            return Ok(());
        }
        let timestamp_ns = self
            .last_timestamps
            .values()
            .copied()
            .max()
            .unwrap_or(self.origin_ns);
        let occurred_at_ms = self.to_ms(timestamp_ns);
        let encoded = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        self.journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .append_event_next(self.session_id, kind, occurred_at_ms, &encoded)
            .map_err(|error| format!("could not append Linux capture terminal event: {error}"))?;
        self.terminal_event_emitted = true;
        Ok(())
    }

    fn to_ms(&self, timestamp_ns: u64) -> i64 {
        timestamp_ns
            .saturating_sub(self.origin_ns)
            .saturating_div(1_000_000)
            .min(i64::MAX as u64) as i64
            + 1
    }
}

impl Drop for LinuxEvidenceRecorder {
    fn drop(&mut self) {
        // Dropping without `stop` deliberately preserves unjournaled .pending
        // files and markers; callers must surface this as recovery work.
        self.writers.clear();
    }
}

#[derive(Clone, Copy)]
enum MediaKind {
    Video {
        width: u32,
        height: u32,
        pixel_format: &'static str,
    },
    Audio {
        sample_rate: u32,
        channels: u16,
    },
}

struct SegmentWriter {
    object_id: Uuid,
    source_id: String,
    segment_index: u64,
    first_timestamp_ns: u64,
    last_timestamp_ns: u64,
    kind: MediaKind,
    pending: PathBuf,
    final_path: PathBuf,
    marker: PathBuf,
    deadline_unix: i64,
    child: Child,
    stdin: Option<ChildStdin>,
    units_written: u64,
    last_frame: Option<Vec<u8>>,
}

impl SegmentWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "segment encoder is closed"))?
            .write_all(bytes)
    }
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn take_child_stdin(mut child: Child) -> Result<(Child, ChildStdin), String> {
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("FFmpeg encoder stdin was not created".to_owned());
    };
    Ok((child, stdin))
}

fn remove_unstarted_artifacts(marker: &Path, pending: &Path, root: &Path) -> Result<(), String> {
    for path in [pending, marker] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove {}: {error}", path.display())),
        }
    }
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync unstarted segment cleanup: {error}"))
}

fn finalize_writer(
    mut writer: SegmentWriter,
    session_id: Uuid,
    origin_ns: u64,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    writer.stdin.take();
    let deadline = Instant::now() + FINISH_DEADLINE;
    let exit = loop {
        match writer
            .child
            .try_wait()
            .map_err(|error| format!("could not wait for FFmpeg: {error}"))?
        {
            Some(status) => break status,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = writer.child.kill();
                let _ = writer.child.wait();
                return Err(format!(
                    "FFmpeg did not finalize source {} within {} seconds; pending file preserved",
                    writer.source_id,
                    FINISH_DEADLINE.as_secs()
                ));
            }
        }
    };
    if !exit.success() {
        return Err(format!(
            "FFmpeg failed to finalize source {}; pending file preserved",
            writer.source_id
        ));
    }
    sync_file(&writer.pending)?;
    let metadata = fs::metadata(&writer.pending)
        .map_err(|error| format!("could not inspect finalized Linux MP4: {error}"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("FFmpeg produced an empty Linux MP4 segment".into());
    }
    validate_mp4_file(&writer.pending)?;
    let content_type = match writer.kind {
        MediaKind::Video { .. } => "video/mp4",
        MediaKind::Audio { .. } => "audio/mp4",
    };
    let started_at_ms = (writer.first_timestamp_ns.saturating_sub(origin_ns) / 1_000_000)
        .min(i64::MAX as u64) as i64
        + 1;
    let ended_at_ms = (writer.last_timestamp_ns.saturating_sub(origin_ns) / 1_000_000)
        .min(i64::MAX as u64) as i64
        + 1;
    write_finalized_marker(
        &writer.marker,
        session_id,
        &writer.source_id,
        writer.object_id,
        writer.segment_index,
        started_at_ms.max(1),
        ended_at_ms.max(started_at_ms.saturating_add(1)),
        writer.first_timestamp_ns,
        writer.deadline_unix,
        content_type,
    )?;
    fs::rename(&writer.pending, &writer.final_path)
        .map_err(|error| format!("could not atomically finalize Linux MP4: {error}"))?;
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync Linux segment directory: {error}"))?;
    let metadata = fs::metadata(&writer.final_path)
        .map_err(|error| format!("could not inspect finalized Linux MP4: {error}"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("FFmpeg produced an empty Linux MP4 segment".into());
    }
    let input = File::open(&writer.final_path)
        .map_err(|error| format!("could not open finalized Linux MP4: {error}"))?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    let segment = journal
        .finalize_segment(
            session_id,
            writer.object_id,
            &writer.source_id,
            writer.segment_index,
            started_at_ms.max(1),
            ended_at_ms.max(started_at_ms.saturating_add(1)),
            content_type,
            input,
        )
        .map_err(|error| format!("could not register finalized Linux MP4 in journal: {error}"))?;
    let event = serde_json::to_vec(&serde_json::json!({
        "objectId": writer.object_id,
        "sourceId": writer.source_id,
        "segmentIndex": writer.segment_index,
        "startedAtMs": started_at_ms.max(1),
        "endedAtMs": ended_at_ms.max(started_at_ms.saturating_add(1)),
        "sha256": segment.registration.sha256,
        "storageState": "local_finalized",
        "mediaValidationState": "pending"
    }))
    .map_err(|error| error.to_string())?;
    if !journal
        .event_exists_exact(
            session_id,
            "evidence.segment_finalized",
            ended_at_ms.max(started_at_ms.saturating_add(1)),
            &event,
        )
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(
                session_id,
                "evidence.segment_finalized",
                ended_at_ms.max(started_at_ms.saturating_add(1)),
                &event,
            )
            .map_err(|error| format!("could not append Linux finalized-segment event: {error}"))?;
    }
    journal
        .record_coverage(
            session_id,
            &CoverageRange {
                source_id: writer.source_id.clone(),
                started_at_ms: started_at_ms.max(1),
                ended_at_ms: ended_at_ms.max(started_at_ms.saturating_add(1)),
                state: CoverageState::Captured,
            },
        )
        .map_err(|error| format!("could not persist finalized Linux capture coverage: {error}"))?;
    drop(journal);
    fs::remove_file(&writer.final_path).map_err(|error| {
        format!("journal accepted segment but staged file cleanup failed: {error}")
    })?;
    fs::remove_file(&writer.marker).map_err(|error| {
        format!("journal accepted segment but recovery marker cleanup failed: {error}")
    })?;
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync finalized Linux evidence cleanup: {error}"))?;
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryMarker {
    session_id: Uuid,
    source_id: String,
    object_id: Uuid,
    segment_index: u64,
    first_timestamp_nanoseconds: u64,
    recording_deadline: i64,
    format: String,
    content_type: String,
    state: String,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

fn write_recovery_marker(
    path: &Path,
    session_id: Uuid,
    source_id: &str,
    object_id: Uuid,
    segment_index: u64,
    timestamp_ns: u64,
    deadline: i64,
    content_type: &str,
) -> Result<(), String> {
    persist_recovery_marker(
        path,
        RecoveryMarker {
            session_id,
            source_id: source_id.to_owned(),
            object_id,
            segment_index,
            first_timestamp_nanoseconds: timestamp_ns,
            recording_deadline: deadline,
            format: "mp4".into(),
            content_type: content_type.to_owned(),
            state: "pending".into(),
            started_at_ms: None,
            ended_at_ms: None,
        },
        true,
    )
}

fn write_finalized_marker(
    path: &Path,
    session_id: Uuid,
    source_id: &str,
    object_id: Uuid,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    first_timestamp_nanoseconds: u64,
    recording_deadline: i64,
    content_type: &str,
) -> Result<(), String> {
    persist_recovery_marker(
        path,
        RecoveryMarker {
            session_id,
            source_id: source_id.to_owned(),
            object_id,
            segment_index,
            first_timestamp_nanoseconds,
            recording_deadline,
            format: "mp4".into(),
            content_type: content_type.to_owned(),
            state: "finalized".into(),
            started_at_ms: Some(started_at_ms),
            ended_at_ms: Some(ended_at_ms),
        },
        false,
    )
}

fn persist_recovery_marker(
    path: &Path,
    marker: RecoveryMarker,
    create_new: bool,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(&marker).map_err(|error| error.to_string())?;
    let parent = path
        .parent()
        .ok_or("recovery marker has no parent directory")?;
    let temp = path.with_extension("pending.json.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|error| format!("could not create Linux recovery marker: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("could not persist Linux recovery marker: {error}"));
    }
    drop(file);
    if create_new && path.exists() {
        let _ = fs::remove_file(&temp);
        return Err("Linux recovery marker already exists".into());
    }
    fs::rename(&temp, path)
        .map_err(|error| format!("could not atomically update Linux recovery marker: {error}"))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync Linux recovery marker directory: {error}"))
}

/// Reconcile only MP4/marker pairs that were atomically marked finalized.
/// Pending encoders and malformed or unmatched artifacts remain untouched and
/// make a new recording fail closed.
fn recover_finalized_segments(
    session_id: Uuid,
    deadline_unix: i64,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<u64, String> {
    let mut media = HashMap::<Uuid, PathBuf>::new();
    let mut pending_media = HashMap::<Uuid, PathBuf>::new();
    let mut markers = HashMap::<Uuid, PathBuf>::new();
    let mut unresolved = false;
    {
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        for segment in journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
        {
            journal
                .record_coverage(
                    session_id,
                    &CoverageRange {
                        source_id: segment.registration.source_id.clone(),
                        started_at_ms: segment.registration.started_at_ms,
                        ended_at_ms: segment.registration.ended_at_ms,
                        state: CoverageState::Captured,
                    },
                )
                .map_err(|error| format!("could not reconcile segment coverage: {error}"))?;
        }
    }
    for entry in fs::read_dir(root)
        .map_err(|error| format!("could not inspect Linux evidence staging: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("could not inspect Linux staging entry: {error}"))?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        let path = entry.path();
        if kind.is_symlink() || kind.is_dir() {
            unresolved = true;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.ends_with(".pending.mp4") {
            let id = &name[1..name.len() - ".pending.mp4".len()];
            if let Ok(id) = Uuid::parse_str(id) {
                pending_media.insert(id, path);
            } else {
                unresolved = true;
            }
        } else if name.starts_with('.') && name.ends_with(".pending.json.tmp") {
            unresolved = true;
        } else if name.ends_with(".mp4") {
            let id = name.trim_end_matches(".mp4");
            if let Ok(id) = Uuid::parse_str(id) {
                media.insert(id, path);
            } else {
                unresolved = true;
            }
        } else if name.starts_with('.') && name.ends_with(".pending.json") {
            let id = &name[1..name.len() - ".pending.json".len()];
            if let Ok(id) = Uuid::parse_str(id) {
                markers.insert(id, path);
            } else {
                unresolved = true;
            }
        }
    }

    let mut recovered = 0_u64;
    let mut object_ids = media.keys().copied().collect::<HashSet<_>>();
    object_ids.extend(pending_media.keys().copied());
    let object_ids = object_ids.into_iter().collect::<Vec<_>>();
    for object_id in object_ids {
        let Some(marker_path) = markers.remove(&object_id) else {
            unresolved = true;
            continue;
        };
        let bytes = fs::read(&marker_path)
            .map_err(|error| format!("could not read Linux recovery marker: {error}"))?;
        if bytes.len() > 64 * 1024 {
            unresolved = true;
            continue;
        }
        let marker: RecoveryMarker = match serde_json::from_slice(&bytes) {
            Ok(marker) => marker,
            Err(_) => {
                unresolved = true;
                continue;
            }
        };
        let (media_path, was_pending) = match media.remove(&object_id) {
            Some(path) => (path, false),
            None => match pending_media.remove(&object_id) {
                Some(path) => (path, true),
                None => {
                    unresolved = true;
                    continue;
                }
            },
        };
        let (Some(started_at_ms), Some(ended_at_ms)) = (marker.started_at_ms, marker.ended_at_ms)
        else {
            unresolved = true;
            continue;
        };
        if marker.state != "finalized"
            || marker.format != "mp4"
            || marker.session_id != session_id
            || marker.object_id != object_id
            || marker.recording_deadline != deadline_unix
            || marker.source_id.is_empty()
            || marker.source_id.len() > 128
            || !matches!(marker.content_type.as_str(), "audio/mp4" | "video/mp4")
            || started_at_ms <= 0
            || ended_at_ms <= started_at_ms
            || ended_at_ms.saturating_sub(started_at_ms) > 30_000
            || started_at_ms
                != marker
                    .first_timestamp_nanoseconds
                    .saturating_div(1_000_000)
                    .min(i64::MAX as u64) as i64
                    + 1
            || validate_mp4_file(&media_path).is_err()
        {
            unresolved = true;
            continue;
        }
        if was_pending {
            let final_path = root.join(format!("{object_id}.mp4"));
            if final_path.exists() {
                unresolved = true;
                continue;
            }
            fs::rename(&media_path, &final_path)
                .map_err(|error| format!("could not finish staged Linux MP4 rename: {error}"))?;
            File::open(root)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| format!("could not sync recovered Linux MP4: {error}"))?;
        }
        let media_path = if was_pending {
            root.join(format!("{object_id}.mp4"))
        } else {
            media_path
        };

        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let existing = journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|segment| segment.registration.object_id == object_id);
        let existing = if let Some(segment) = existing {
            let registration = &segment.registration;
            if segment.session_id != session_id
                || registration.source_id != marker.source_id
                || registration.segment_index != marker.segment_index
                || registration.started_at_ms != started_at_ms
                || registration.ended_at_ms != ended_at_ms
                || registration.content_type != marker.content_type
            {
                unresolved = true;
                continue;
            }
            let state = journal
                .segment_receipt(object_id)
                .map_err(|error| error.to_string())?
                .state;
            if !matches!(state.as_str(), "finalized" | "uploading" | "confirmed")
                || registration.size_bytes
                    != fs::metadata(&media_path)
                        .map_err(|error| error.to_string())?
                        .len()
                || registration.sha256 != sha256_file(&media_path)?
            {
                unresolved = true;
                continue;
            }
            Some(segment)
        } else {
            None
        };
        let segment = if let Some(segment) = existing {
            segment
        } else {
            let input = File::open(&media_path)
                .map_err(|error| format!("could not open staged Linux MP4: {error}"))?;
            journal
                .finalize_segment(
                    session_id,
                    object_id,
                    &marker.source_id,
                    marker.segment_index,
                    started_at_ms,
                    ended_at_ms,
                    &marker.content_type,
                    input,
                )
                .map_err(|error| format!("could not reconcile staged Linux segment: {error}"))?
        };
        journal
            .record_coverage(
                session_id,
                &CoverageRange {
                    source_id: marker.source_id.clone(),
                    started_at_ms,
                    ended_at_ms,
                    state: CoverageState::Captured,
                },
            )
            .map_err(|error| error.to_string())?;
        let event = serde_json::to_vec(&serde_json::json!({
            "objectId": object_id,
            "sourceId": marker.source_id,
            "segmentIndex": marker.segment_index,
            "startedAtMs": started_at_ms,
            "endedAtMs": ended_at_ms,
            "sha256": segment.registration.sha256,
            "storageState": "local_finalized",
            "mediaValidationState": "pending"
        }))
        .map_err(|error| error.to_string())?;
        if !journal
            .event_exists_exact(
                session_id,
                "evidence.segment_finalized",
                ended_at_ms,
                &event,
            )
            .map_err(|error| error.to_string())?
        {
            journal
                .append_event_next(
                    session_id,
                    "evidence.segment_finalized",
                    ended_at_ms,
                    &event,
                )
                .map_err(|error| error.to_string())?;
        }
        drop(journal);
        fs::remove_file(&media_path)
            .map_err(|error| format!("could not remove reconciled Linux MP4: {error}"))?;
        fs::remove_file(&marker_path)
            .map_err(|error| format!("could not remove reconciled Linux marker: {error}"))?;
        File::open(root)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("could not sync Linux recovery cleanup: {error}"))?;
        recovered = recovered.saturating_add(1);
    }
    for (object_id, marker_path) in markers.drain() {
        let bytes = fs::read(&marker_path).map_err(|error| error.to_string())?;
        let marker: RecoveryMarker = match serde_json::from_slice(&bytes) {
            Ok(marker) => marker,
            Err(_) => {
                unresolved = true;
                continue;
            }
        };
        let Some((started_at_ms, ended_at_ms)) = marker.started_at_ms.zip(marker.ended_at_ms)
        else {
            unresolved = true;
            continue;
        };
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let existing = journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|segment| segment.registration.object_id == object_id);
        let Some(segment) = existing else {
            unresolved = true;
            continue;
        };
        let state = journal
            .segment_receipt(object_id)
            .map_err(|error| error.to_string())?
            .state;
        if marker.state != "finalized"
            || marker.session_id != session_id
            || marker.object_id != object_id
            || marker.recording_deadline != deadline_unix
            || segment.registration.source_id != marker.source_id
            || segment.registration.segment_index != marker.segment_index
            || segment.registration.started_at_ms != started_at_ms
            || segment.registration.ended_at_ms != ended_at_ms
            || segment.registration.content_type != marker.content_type
            || !matches!(
                state.as_str(),
                "finalized" | "uploading" | "confirmed" | "deleted"
            )
        {
            unresolved = true;
            continue;
        }
        drop(journal);
        fs::remove_file(&marker_path)
            .map_err(|error| format!("could not remove reconciled Linux marker: {error}"))?;
        File::open(root)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("could not sync Linux recovery cleanup: {error}"))?;
    }
    if !pending_media.is_empty() || !media.is_empty() {
        unresolved = true;
    }
    if unresolved {
        return Err("Linux evidence staging contains pending, malformed, or unmatched artifacts; files were preserved and must be reconciled manually".into());
    }
    Ok(recovered)
}

fn validate_mp4_file(path: &Path) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || !(16..=5 * 1024 * 1024 * 1024).contains(&metadata.len()) {
        return Err("staged MP4 size is outside supported bounds".into());
    }
    let mut header = [0_u8; 12];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|error| error.to_string())?;
    if &header[4..8] != b"ftyp" {
        return Err("staged file does not contain an MP4 ftyp box".into());
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn sync_file(path: &Path) -> Result<(), String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("could not sync FFmpeg segment: {error}"))
}

fn contains_staged_evidence(directory: &Path) -> Result<bool, String> {
    for entry in fs::read_dir(directory)
        .map_err(|error| format!("could not inspect Linux evidence staging: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("could not inspect Linux staging entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect Linux staging entry type: {error}"))?;
        if file_type.is_dir() {
            if contains_staged_evidence(&entry.path())? {
                return Ok(true);
            }
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".mp4")
                || name.ends_with(".pending")
                || name.ends_with(".pending.json")
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn locate_ffmpeg() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PROCTORING_FFMPEG") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err("PROCTORING_FFMPEG does not point to a file".into());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join("ffmpeg");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("FFmpeg is unavailable; Linux raw capture cannot produce reviewable MP4 evidence".into())
}

fn verify_ffmpeg(path: &Path) -> Result<(), String> {
    let output = Command::new(path)
        .args(["-hide_banner", "-encoders"])
        .output()
        .map_err(|error| format!("could not inspect FFmpeg encoders: {error}"))?;
    if !output.status.success() {
        return Err("FFmpeg encoder query failed".into());
    }
    let encoders = String::from_utf8_lossy(&output.stdout);
    if !encoders.lines().any(|line| line.contains("libx264"))
        || !encoders.lines().any(|line| line.contains(" aac "))
    {
        return Err(
            "FFmpeg must provide libx264 and AAC encoders; no evidence recording was started"
                .into(),
        );
    }
    Ok(())
}

fn raw_pixel_format(format: &str, width: u32) -> Option<(&'static str, usize)> {
    match format.to_ascii_lowercase().as_str() {
        "bgrx" | "bgr_4" => Some(("bgr0", width as usize * 4)),
        "rgbx" | "rgb_4" => Some(("rgb0", width as usize * 4)),
        "bgra" => Some(("bgra", width as usize * 4)),
        "rgba" => Some(("rgba", width as usize * 4)),
        "bgr" | "bgr24" => Some(("bgr24", width as usize * 3)),
        "rgb" | "rgb24" => Some(("rgb24", width as usize * 3)),
        _ => None,
    }
}

fn audio_source_id(device_id: &str, role: AudioRole) -> String {
    let role = match role {
        AudioRole::Microphone => "microphone",
        AudioRole::SystemAudio => "systemAudio",
    };
    format!("audio:{role}:{device_id}")
}

fn unix_seconds() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}
