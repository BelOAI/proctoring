//! Linux raw-capture consumer and local fMP4 segment finalizer.

use crate::linux_fmp4::{Fmp4Encoder, SourceFormat};
use proctoring_client_core::Journal;
use proctoring_contracts::{CoverageRange, CoverageState};
use proctoring_linux_capture::{AudioMessage, AudioRole, VideoEvent, VideoFrame};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SEGMENT_NS: u64 = 30_000_000_000;
const VIDEO_FPS: u64 = 30;
const MAX_VIDEO_SEGMENT_UNITS: u64 = SEGMENT_NS * VIDEO_FPS / 1_000_000_000;
const VIDEO_FRAME_DURATION_NS: u64 = 33_333_334;
const MAX_VIDEO_GAP_NS: u64 = 3_000_000_000;
const RECOVERY_CHECKPOINT_INTERVAL_NS: u64 = 1_000_000_000;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECOVERY_MEDIA_BYTES: usize = proctoring_contracts::fmp4::MAX_OBJECT_BYTES;
const MAX_DIMENSION: u32 = 8_192;
const MAX_ENCODERS: usize = 32;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxRecorderStatus {
    pub state: String,
    pub muxer: String,
    pub session_id: Option<String>,
    pub recording_id: Option<String>,
    pub finalized_segments: u64,
    pub sampled_sources: usize,
    pub coverage_records: u64,
    pub last_error: Option<String>,
}

impl Default for LinuxRecorderStatus {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            muxer: "unavailable".into(),
            session_id: None,
            recording_id: None,
            finalized_segments: 0,
            sampled_sources: 0,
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
    timeline_anchor_ns: u64,
    monotonic_anchor: Instant,
    deadline_unix: i64,
    root: PathBuf,
    journal: Arc<Mutex<Journal>>,
    writers: HashMap<String, SegmentWriter>,
    next_indices: HashMap<String, u64>,
    last_timestamps: HashMap<String, u64>,
    known_sources: HashSet<String>,
    source_liveness: HashMap<String, SourceLiveness>,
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
        let mut status = LinuxRecorderStatus {
            state: "recording".into(),
            muxer: "libavcodec-libavformat-fmp4-v1".into(),
            session_id: Some(session_id.to_string()),
            recording_id: Some(Uuid::new_v4().to_string()),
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
            timeline_anchor_ns: origin_ns,
            monotonic_anchor: Instant::now(),
            deadline_unix,
            root,
            journal,
            writers: HashMap::new(),
            next_indices,
            last_timestamps: HashMap::new(),
            known_sources: HashSet::new(),
            source_liveness: HashMap::new(),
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
        if self.check_deadline()? {
            return Ok(true);
        }

        let now_ns = self.monotonic_now_ns();
        let due_sources = self
            .writers
            .iter()
            .filter(|(_, writer)| segment_rotation_due(writer.first_timestamp_ns, now_ns))
            .map(|(source, _)| source.clone())
            .collect::<Vec<_>>();
        for source in due_sources {
            self.close_source(&source)?;
        }
        let sources = self.source_liveness.keys().cloned().collect::<Vec<_>>();
        for source in sources {
            if self.writers.contains_key(&source) {
                continue;
            }
            while let Some((start_ns, end_ns, state)) = self
                .source_liveness
                .get(&source)
                .and_then(|liveness| liveness.next_idle_range(now_ns))
            {
                let reason = match state {
                    CoverageState::Unavailable => "configured source produced no first sample",
                    CoverageState::Gap => "source produced no samples during capture",
                    CoverageState::Captured => unreachable!(),
                    CoverageState::Pending => unreachable!(),
                };
                self.record_range(&source, start_ns, end_ns, state, reason)?;
                if let Some(liveness) = self.source_liveness.get_mut(&source) {
                    liveness.reported_until_ns = end_ns;
                }
            }
        }
        Ok(false)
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
        // The supplied timestamp comes from SessionClock, whose timebase is
        // monotonic. Anchor timer-driven segment rotation to that same clock.
        self.timeline_anchor_ns = started_at_ns;
        self.monotonic_anchor = Instant::now();
        let mut sources = display_source_ids.to_vec();
        sources.extend(
            audio
                .iter()
                .map(|(device_id, role)| audio_source_id(device_id, *role)),
        );
        sources.sort();
        sources.dedup();
        for source in &sources {
            self.known_sources.insert(source.clone());
            self.source_liveness
                .insert(source.clone(), SourceLiveness::new(started_at_ns));
        }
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
                    .source_liveness
                    .get(&source_id)
                    .map(|liveness| liveness.reported_until_ns)
                    .or_else(|| self.last_timestamps.get(&source_id).copied())
                    .unwrap_or(timestamp_ns);
                if timestamp_ns > start {
                    self.record_range(
                        &source_id,
                        start,
                        timestamp_ns,
                        CoverageState::Gap,
                        &reason,
                    )?;
                }
                self.reset_source_liveness(&source_id, timestamp_ns);
                Ok(())
            }
            VideoEvent::SourceUnavailable { source_id, reason } => {
                self.known_sources.insert(source_id.clone());
                let at = self
                    .last_timestamps
                    .get(&source_id)
                    .copied()
                    .unwrap_or(self.origin_ns);
                self.close_source(&source_id)?;
                self.record_point(&source_id, at, CoverageState::Unavailable, &reason)?;
                self.reset_source_liveness(&source_id, self.monotonic_now_ns());
                Ok(())
            }
            VideoEvent::SourceRecovered {
                source_id,
                timestamp_ns,
            } => {
                self.known_sources.insert(source_id.clone());
                let start = self
                    .source_liveness
                    .get(&source_id)
                    .map(|liveness| liveness.reported_until_ns)
                    .or_else(|| self.last_timestamps.get(&source_id).copied())
                    .unwrap_or(timestamp_ns);
                if timestamp_ns > start {
                    self.record_range(
                        &source_id,
                        start,
                        timestamp_ns,
                        CoverageState::Gap,
                        "PipeWire source recovered after interruption",
                    )?;
                }
                self.reset_source_liveness(&source_id, timestamp_ns);
                Ok(())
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
                    self.reset_source_liveness(&source, self.monotonic_now_ns());
                }
                self.status.last_error = Some(format!("PipeWire worker stopped: {reason}"));
                Ok(())
            }
            VideoEvent::SourceStarted {
                source_id,
                timestamp_ns,
            } => {
                self.known_sources.insert(source_id.clone());
                self.reset_source_liveness(&source_id, timestamp_ns);
                Ok(())
            }
            VideoEvent::Topology { streams } => {
                let now_ns = self.monotonic_now_ns();
                for stream in streams {
                    let source = stream.pipewire_serial.map_or_else(
                        || format!("display-node:{}", stream.node_id),
                        |serial| format!("display:{serial}"),
                    );
                    self.known_sources.insert(source.clone());
                    self.source_liveness
                        .entry(source)
                        .or_insert_with(|| SourceLiveness::new(now_ns));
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
                    let source = audio_source_id(source_id, role);
                    self.known_sources.insert(source.clone());
                    self.reset_source_liveness(&source, timestamp_ns);
                    return self.record_point(
                        &source,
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
                if let Some(expected) = self
                    .writers
                    .get(&source)
                    .map(|writer| writer.last_timestamp_ns)
                    .or_else(|| self.last_timestamps.get(&source).copied())
                {
                    let delta = timestamp_ns.abs_diff(expected);
                    if timestamp_ns < expected && delta > 80_000_000 {
                        return self.record_point(
                            &source,
                            timestamp_ns,
                            CoverageState::Unavailable,
                            "audio packet arrived out of timeline order",
                        );
                    }
                }
                self.record_idle_gap_to(
                    &source,
                    timestamp_ns,
                    80_000_000,
                    "audio packet timestamp discontinuity",
                )?;
                // Rotate against the packet's end. If the packet straddles a
                // 30-second boundary, put the complete packet in the next
                // object instead of making an oversized, permanently rejected
                // fMP4 registration.
                self.rotate_if_needed(
                    &source,
                    audio_packet_end_ns(timestamp_ns, packet_frames, sample_rate),
                )?;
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
                let accepted_through_ns = timestamp_ns.saturating_add(packet_duration_ns);
                let checkpoint = writer.checkpoint_possible_acceptance(accepted_through_ns);
                if let Err(error) = checkpoint {
                    self.fail_source(&source, timestamp_ns, &error);
                    return Err(error);
                }
                if let Err(error) = writer.write_audio(&samples_f32) {
                    self.fail_source(&source, timestamp_ns, &error);
                    return Err(error);
                }
                writer.last_timestamp_ns = accepted_through_ns;
                writer.units_written = writer.units_written.saturating_add(1);
                self.last_timestamps
                    .insert(source.clone(), accepted_through_ns);
                self.note_source_sample(&source, accepted_through_ns);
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
                    .source_liveness
                    .get(&source)
                    .map(|liveness| liveness.reported_until_ns)
                    .or_else(|| self.last_timestamps.get(&source).copied())
                    .unwrap_or(timestamp_ns);
                if timestamp_ns > start {
                    self.record_range(&source, start, timestamp_ns, CoverageState::Gap, &reason)?;
                }
                self.reset_source_liveness(&source, timestamp_ns);
                Ok(())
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
        // A rotation can otherwise discard the old writer before the slot
        // calculation below notices that this frame arrived after a long
        // interruption. Persist the gap against the old segment first.
        self.record_idle_gap_to(
            &frame.source_id,
            frame.timestamp_ns,
            MAX_VIDEO_GAP_NS,
            "video timestamp gap exceeded 3 seconds",
        )?;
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
            let target = video_slot(elapsed);
            if !video_slot_fits_segment(elapsed) {
                // A variable-rate source can deliver a frame just before the
                // wall-clock rotation whose rounded slot is already at the
                // exclusive end of this object. The previous encoded frame
                // covers through the boundary; appending this would create a
                // 901st sample and an overlong fMP4.
                return Ok(());
            } else if target > units_written.saturating_add(90) {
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
                // The encoder uses a fixed 30 fps time base. A frame that maps
                // to an already occupied slot cannot be represented without
                // moving its timestamp earlier, so make the loss auditable.
                return self.record_point(
                    &frame.source_id,
                    frame.timestamp_ns,
                    CoverageState::Unavailable,
                    "video frame arrived too late for its 30 fps presentation slot",
                );
            } else if target > units_written {
                if let Some(previous) = previous {
                    let proposed_accepted_through_ns =
                        frame.timestamp_ns.saturating_add(VIDEO_FRAME_DURATION_NS);
                    let checkpoint = self
                        .writers
                        .get_mut(&frame.source_id)
                        .expect("video writer exists")
                        .checkpoint_proposed_acceptance(proposed_accepted_through_ns);
                    if let Err(error) = checkpoint {
                        self.fail_source(&frame.source_id, frame.timestamp_ns, &error);
                        return Err(error);
                    }
                    let writer = self
                        .writers
                        .get_mut(&frame.source_id)
                        .expect("video writer exists");
                    for _ in units_written..target {
                        if let Err(reason) = writer.write_video(&previous) {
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
        let accepted_through_ns = frame.timestamp_ns.saturating_add(VIDEO_FRAME_DURATION_NS);
        let checkpoint = writer.checkpoint_possible_acceptance(accepted_through_ns);
        if let Err(error) = checkpoint {
            self.fail_source(&frame.source_id, frame.timestamp_ns, &error);
            return Err(error);
        }
        if let Err(error) = writer.write_video(&packed) {
            self.fail_source(&frame.source_id, frame.timestamp_ns, &error);
            return Err(error);
        }
        writer.last_frame = Some(packed);
        writer.last_timestamp_ns = frame.timestamp_ns;
        writer.units_written = writer.units_written.saturating_add(1);
        self.last_timestamps.insert(
            frame.source_id.clone(),
            frame.timestamp_ns.saturating_add(VIDEO_FRAME_DURATION_NS),
        );
        self.note_source_sample(
            &frame.source_id,
            frame.timestamp_ns.saturating_add(VIDEO_FRAME_DURATION_NS),
        );
        Ok(())
    }

    fn rotate_if_needed(&mut self, source: &str, timestamp_ns: u64) -> Result<(), String> {
        let due = self
            .writers
            .get(source)
            .is_some_and(|writer| segment_rotation_due(writer.first_timestamp_ns, timestamp_ns));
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
        let recovery_marker = write_recovery_marker(
            &marker,
            self.session_id,
            source,
            object_id,
            segment_index,
            timestamp_ns,
            self.deadline_unix,
            self.origin_ns,
            content_type,
        )?;
        let source_format = match kind {
            MediaKind::Video {
                width,
                height,
                pixel_format,
            } => SourceFormat::Video {
                width,
                height,
                pixel_format,
            },
            MediaKind::Audio {
                sample_rate,
                channels,
            } => SourceFormat::Audio {
                sample_rate,
                channels,
            },
        };
        let encoder = match Fmp4Encoder::create(&pending, source_format) {
            Ok(encoder) => encoder,
            Err(error) => {
                remove_unstarted_artifacts(&marker, &pending, &self.root).map_err(|cleanup| {
                    format!(
                        "libav encoder start failed ({error}); artifact cleanup failed: {cleanup}"
                    )
                })?;
                return Err(format!("could not start native fMP4 encoder: {error}"));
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
            marker: marker.clone(),
            deadline_unix: self.deadline_unix,
            recovery_marker,
            recovery_marker_path: marker.clone(),
            encoder: Some(encoder),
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
        let ended = writer.accepted_through_ns().max(started.saturating_add(1));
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
                // finalize_writer records captured coverage in the same
                // durable path as segment registration. Avoid a duplicate
                // status increment and duplicate journal write here.
                self.status.coverage_records = self.status.coverage_records.saturating_add(1);
                Ok(())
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

    fn monotonic_now_ns(&self) -> u64 {
        self.timeline_anchor_ns.saturating_add(
            self.monotonic_anchor
                .elapsed()
                .as_nanos()
                .min(u64::MAX as u128) as u64,
        )
    }

    fn reset_source_liveness(&mut self, source: &str, timestamp_ns: u64) {
        self.known_sources.insert(source.to_owned());
        let liveness = self
            .source_liveness
            .entry(source.to_owned())
            .or_insert_with(|| SourceLiveness::new(timestamp_ns));
        liveness.last_activity_ns = timestamp_ns;
        liveness.reported_until_ns = liveness.reported_until_ns.max(timestamp_ns);
    }

    fn note_source_sample(&mut self, source: &str, timestamp_ns: u64) {
        self.reset_source_liveness(source, timestamp_ns);
        if let Some(liveness) = self.source_liveness.get_mut(source) {
            if !liveness.has_sample {
                liveness.has_sample = true;
                self.status.sampled_sources += 1;
            }
        }
    }

    /// Close any idle interval before accepting a new sample. The reported
    /// watermark makes this disjoint from idle ranges already persisted by
    /// `tick`, including after a timed segment rotation.
    fn record_idle_gap_to(
        &mut self,
        source: &str,
        timestamp_ns: u64,
        threshold_ns: u64,
        reason: &str,
    ) -> Result<(), String> {
        let Some(liveness) = self.source_liveness.get(source) else {
            return Ok(());
        };
        if timestamp_ns.saturating_sub(liveness.last_activity_ns) <= threshold_ns {
            return Ok(());
        }
        let mut start_ns = liveness.last_activity_ns.max(liveness.reported_until_ns);
        if start_ns >= timestamp_ns {
            return Ok(());
        }
        let state = if liveness.has_sample {
            CoverageState::Gap
        } else {
            CoverageState::Unavailable
        };
        self.close_source(source)?;
        while start_ns < timestamp_ns {
            let end_ns = start_ns.saturating_add(MAX_VIDEO_GAP_NS).min(timestamp_ns);
            self.record_range(source, start_ns, end_ns, state.clone(), reason)?;
            start_ns = end_ns;
        }
        if let Some(liveness) = self.source_liveness.get_mut(source) {
            liveness.reported_until_ns = liveness.reported_until_ns.max(timestamp_ns);
        }
        Ok(())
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
                CoverageState::Pending => unreachable!(),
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
    recovery_marker: RecoveryMarker,
    recovery_marker_path: PathBuf,
    encoder: Option<Fmp4Encoder>,
    units_written: u64,
    last_frame: Option<Vec<u8>>,
}

struct SourceLiveness {
    last_activity_ns: u64,
    reported_until_ns: u64,
    has_sample: bool,
}

impl SourceLiveness {
    fn new(timestamp_ns: u64) -> Self {
        Self {
            last_activity_ns: timestamp_ns,
            reported_until_ns: timestamp_ns,
            has_sample: false,
        }
    }

    fn next_idle_range(&self, now_ns: u64) -> Option<(u64, u64, CoverageState)> {
        let elapsed_ns = now_ns.saturating_sub(self.last_activity_ns);
        let completed_windows = elapsed_ns / MAX_VIDEO_GAP_NS;
        let idle_end_ns = self
            .last_activity_ns
            .saturating_add(completed_windows.saturating_mul(MAX_VIDEO_GAP_NS));
        let start_ns = self.last_activity_ns.max(self.reported_until_ns);
        if start_ns >= idle_end_ns {
            return None;
        }
        let end_ns = start_ns.saturating_add(MAX_VIDEO_GAP_NS).min(idle_end_ns);
        let state = if self.has_sample {
            CoverageState::Gap
        } else {
            CoverageState::Unavailable
        };
        Some((start_ns, end_ns, state))
    }
}

impl SegmentWriter {
    fn accepted_through_ns(&self) -> u64 {
        match self.kind {
            MediaKind::Video { .. } => self
                .last_timestamp_ns
                .saturating_add(VIDEO_FRAME_DURATION_NS),
            MediaKind::Audio { .. } => self.last_timestamp_ns,
        }
    }

    fn write_video(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.encoder
            .as_mut()
            .ok_or("segment encoder is closed")?
            .write_video(bytes)
    }

    fn write_audio(&mut self, samples: &[f32]) -> Result<(), String> {
        self.encoder
            .as_mut()
            .ok_or("segment encoder is closed")?
            .write_audio(samples)
    }

    fn checkpoint_possible_acceptance(&mut self, accepted_through_ns: u64) -> Result<(), String> {
        let should_checkpoint = self
            .recovery_marker
            .last_accepted_timestamp_exclusive_nanoseconds
            .is_none_or(|persisted| {
                accepted_through_ns.saturating_sub(persisted) >= RECOVERY_CHECKPOINT_INTERVAL_NS
            })
            || self.recovery_marker.media_may_have_been_accepted == Some(false);
        self.recovery_marker.media_may_have_been_accepted = Some(true);
        if should_checkpoint {
            // The upcoming packet has not reached the codec yet. Only bind
            // bytes through the last successfully accepted input.
            if matches!(self.kind, MediaKind::Audio { .. }) && self.units_written > 0 {
                let observed = crate::audio_recovery::AudioCheckpoint::observe(
                    &self.pending,
                    self.recovery_marker.audio_binding(),
                    self.last_timestamp_ns
                        .saturating_sub(self.first_timestamp_ns)
                        / 1_000_000,
                );
                if observed.is_some() {
                    self.recovery_marker.audio_checkpoint = observed;
                }
            }
            self.checkpoint_proposed_acceptance(accepted_through_ns)?;
        }
        Ok(())
    }

    fn checkpoint_proposed_acceptance(&mut self, accepted_through_ns: u64) -> Result<(), String> {
        self.recovery_marker.media_may_have_been_accepted = Some(true);
        self.recovery_marker
            .last_accepted_timestamp_exclusive_nanoseconds = Some(accepted_through_ns);
        persist_recovery_marker(
            &self.recovery_marker_path,
            self.recovery_marker.clone(),
            false,
        )
    }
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
    if writer.units_written == 0 {
        return Err(format!(
            "Linux encoder for source {} received no accepted media units; pending artifacts were preserved",
            writer.source_id
        ));
    }
    writer
        .encoder
        .take()
        .ok_or("segment encoder is closed")?
        .finish()
        .map_err(|error| {
            format!(
                "native encoder failed to finalize source {}: {error}; pending file preserved",
                writer.source_id
            )
        })?;
    sync_file(&writer.pending)?;
    let metadata = fs::metadata(&writer.pending)
        .map_err(|error| format!("could not inspect finalized Linux MP4: {error}"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("FFmpeg produced an empty Linux MP4 segment".into());
    }
    validate_fmp4_file(
        &writer.pending,
        match writer.kind {
            MediaKind::Video { .. } => proctoring_contracts::fmp4::TrackKind::Video,
            MediaKind::Audio { .. } => proctoring_contracts::fmp4::TrackKind::Audio,
        },
    )?;
    let content_type = match writer.kind {
        MediaKind::Video { .. } => "video/mp4",
        MediaKind::Audio { .. } => "audio/mp4",
    };
    let accepted_through_ns = writer.accepted_through_ns();
    let started_at_ms = (writer.first_timestamp_ns.saturating_sub(origin_ns) / 1_000_000)
        .min(i64::MAX as u64) as i64
        + 1;
    let ended_at_ms =
        (accepted_through_ns.saturating_sub(origin_ns) / 1_000_000).min(i64::MAX as u64) as i64 + 1;
    write_finalized_marker(
        &writer.marker,
        session_id,
        &writer.source_id,
        writer.object_id,
        writer.segment_index,
        started_at_ms.max(1),
        ended_at_ms.max(started_at_ms.saturating_add(1)),
        writer.first_timestamp_ns,
        writer
            .recovery_marker
            .timeline_origin_nanoseconds
            .ok_or("recovery marker has no timeline origin")?,
        accepted_through_ns,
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
    #[serde(default)]
    schema_version: u32,
    session_id: Uuid,
    source_id: String,
    object_id: Uuid,
    segment_index: u64,
    first_timestamp_nanoseconds: u64,
    /// Session-clock base used when converting monotonic nanoseconds to review time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeline_origin_nanoseconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Exclusive end timestamp of the last accepted media unit.
    last_accepted_timestamp_exclusive_nanoseconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    partial_media_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_checkpoint: Option<crate::audio_recovery::AudioCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_may_have_been_accepted: Option<bool>,
    recording_deadline: i64,
    format: String,
    content_type: String,
    state: String,
    started_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
}

impl RecoveryMarker {
    fn audio_binding(&self) -> impl Serialize + '_ {
        (
            self.session_id,
            &self.source_id,
            self.object_id,
            self.segment_index,
            self.first_timestamp_nanoseconds,
            self.timeline_origin_nanoseconds,
            self.recording_deadline,
        )
    }
}

fn write_recovery_marker(
    path: &Path,
    session_id: Uuid,
    source_id: &str,
    object_id: Uuid,
    segment_index: u64,
    timestamp_ns: u64,
    deadline: i64,
    timeline_origin_ns: u64,
    content_type: &str,
) -> Result<RecoveryMarker, String> {
    let marker = RecoveryMarker {
        schema_version: 2,
        session_id,
        source_id: source_id.to_owned(),
        object_id,
        segment_index,
        first_timestamp_nanoseconds: timestamp_ns,
        timeline_origin_nanoseconds: Some(timeline_origin_ns),
        last_accepted_timestamp_exclusive_nanoseconds: None,
        audio_checkpoint: None,
        partial_media_present: None,
        media_may_have_been_accepted: Some(false),
        recording_deadline: deadline,
        format: "mp4".into(),
        content_type: content_type.to_owned(),
        state: "pending".into(),
        started_at_ms: None,
        ended_at_ms: None,
    };
    persist_recovery_marker(path, marker.clone(), true)?;
    Ok(marker)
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
    timeline_origin_nanoseconds: u64,
    last_accepted_timestamp_exclusive_nanoseconds: u64,
    recording_deadline: i64,
    content_type: &str,
) -> Result<(), String> {
    persist_recovery_marker(
        path,
        RecoveryMarker {
            schema_version: 2,
            session_id,
            source_id: source_id.to_owned(),
            object_id,
            segment_index,
            first_timestamp_nanoseconds,
            timeline_origin_nanoseconds: Some(timeline_origin_nanoseconds),
            last_accepted_timestamp_exclusive_nanoseconds: Some(
                last_accepted_timestamp_exclusive_nanoseconds,
            ),
            audio_checkpoint: None,
            partial_media_present: Some(false),
            media_may_have_been_accepted: Some(true),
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

/// Reconcile finalized media and explicitly account for encoder artifacts left
/// by a process interruption. Untrusted or unmatched artifacts remain untouched
/// and make a new recording fail closed.
fn recover_finalized_segments(
    session_id: Uuid,
    deadline_unix: i64,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<u64, String> {
    let mut media = HashMap::<Uuid, PathBuf>::new();
    let mut pending_media = HashMap::<Uuid, PathBuf>::new();
    let mut markers = HashMap::<Uuid, PathBuf>::new();
    let mut marker_temps = HashMap::<Uuid, PathBuf>::new();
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
            if let Some(id) = recovery_temp_object_id(&name) {
                if marker_temps.insert(id, path).is_some() {
                    unresolved = true;
                }
            } else {
                unresolved = true;
            }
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

    for (object_id, temp_path) in marker_temps {
        let Some(stable_path) = markers.get(&object_id).cloned() else {
            unresolved = true;
            continue;
        };
        let has_pending_media = pending_media.contains_key(&object_id);
        let has_final_media = media.contains_key(&object_id);
        let has_journal_segment = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
            .iter()
            .any(|segment| segment.registration.object_id == object_id);
        if !reconcile_recovery_marker_temp(
            object_id,
            &temp_path,
            &stable_path,
            session_id,
            deadline_unix,
            has_pending_media,
            has_final_media,
            has_journal_segment,
            root,
        )? {
            unresolved = true;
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
        let media_kind = match marker.content_type.as_str() {
            "video/mp4" => proctoring_contracts::fmp4::TrackKind::Video,
            "audio/mp4" => proctoring_contracts::fmp4::TrackKind::Audio,
            _ => {
                unresolved = true;
                continue;
            }
        };
        if was_pending && is_recoverable_interruption(&marker, session_id, object_id, deadline_unix)
        {
            if let Some(prefix) = recoverable_interrupted_media_prefix_from_file(
                &media_path,
                &marker,
                session_id,
                object_id,
                deadline_unix,
            ) {
                account_recovered_media_prefix(session_id, &marker_path, marker, prefix, journal)?;
            } else {
                account_interrupted_encoder(session_id, &marker_path, marker, true, journal)?;
            }
            continue;
        }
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
            || started_at_ms <= 0
            || ended_at_ms <= started_at_ms
            || ended_at_ms.saturating_sub(started_at_ms) > 30_000
            || started_at_ms
                != marker
                    .first_timestamp_nanoseconds
                    .saturating_sub(marker.timeline_origin_nanoseconds.unwrap_or(0))
                    .saturating_div(1_000_000)
                    .min(i64::MAX as u64) as i64
                    + 1
            || validate_fmp4_file(&media_path, media_kind).is_err()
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
        if is_recoverable_interruption(&marker, session_id, object_id, deadline_unix) {
            account_interrupted_encoder(session_id, &marker_path, marker, false, journal)?;
            continue;
        }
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

struct RecoveredMediaPrefix {
    object_id: Uuid,
    started_at_ms: i64,
    ended_at_ms: i64,
    conservative_end_at_ms: i64,
    sha256: String,
    bytes: Vec<u8>,
}

fn recoverable_interrupted_media_prefix_from_file(
    path: &Path,
    marker: &RecoveryMarker,
    session_id: Uuid,
    object_id: Uuid,
    deadline_unix: i64,
) -> Option<RecoveredMediaPrefix> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file()
        || metadata.len() == 0
        || metadata.len() > MAX_RECOVERY_MEDIA_BYTES as u64
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)
        .ok()?
        .take(MAX_RECOVERY_MEDIA_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != metadata.len() || bytes.len() > MAX_RECOVERY_MEDIA_BYTES {
        return None;
    }
    recoverable_interrupted_media_prefix(&bytes, marker, session_id, object_id, deadline_unix)
}

fn recoverable_interrupted_media_prefix(
    media: &[u8],
    marker: &RecoveryMarker,
    session_id: Uuid,
    object_id: Uuid,
    deadline_unix: i64,
) -> Option<RecoveredMediaPrefix> {
    if !is_recoverable_interruption(marker, session_id, object_id, deadline_unix) {
        return None;
    }
    let (prefix_len, duration_ns) = if marker.content_type == "audio/mp4" {
        let (len, ms) = marker
            .audio_checkpoint
            .as_ref()?
            .recover(media, marker.audio_binding())?;
        let ns = ms.checked_mul(1_000_000)?;
        if marker.first_timestamp_nanoseconds.checked_add(ns)?
            > marker.last_accepted_timestamp_exclusive_nanoseconds?
        {
            return None;
        }
        (len, ns)
    } else {
        let kind = proctoring_contracts::fmp4::TrackKind::Video;
        let len = proctoring_contracts::fmp4::recoverable_prefix(media, kind).ok()?;
        let duration = validate_fmp4_bytes(media.get(..len)?, kind).ok()?.duration;
        let ns =
            (u128::from(duration.ticks) * 1_000_000_000).div_ceil(u128::from(duration.timescale));
        (len, u64::try_from(ns).ok()?)
    };
    let bytes = media.get(..prefix_len)?.to_vec();
    let origin_ns = marker.timeline_origin_nanoseconds?;
    let accepted_ns = marker.last_accepted_timestamp_exclusive_nanoseconds?;
    let conservative_end_ns = accepted_ns.checked_add(RECOVERY_CHECKPOINT_INTERVAL_NS)?;
    let media_end_ns = marker
        .first_timestamp_nanoseconds
        .checked_add(duration_ns)?;
    if media_end_ns > conservative_end_ns {
        return None;
    }
    let started_offset_ns = marker.first_timestamp_nanoseconds.checked_sub(origin_ns)?;
    let ended_offset_ns = media_end_ns.checked_sub(origin_ns)?;
    let conservative_end_offset_ns = conservative_end_ns.checked_sub(origin_ns)?;
    let started_at_ms = i64::try_from(started_offset_ns / 1_000_000)
        .ok()?
        .checked_add(1)?;
    let ended_at_ms = i64::try_from(ended_offset_ns / 1_000_000)
        .ok()?
        .checked_add(1)?;
    let conservative_end_at_ms =
        ceil_nanoseconds_to_milliseconds(conservative_end_offset_ns)?.checked_add(1)?;
    if started_at_ms <= 0
        || ended_at_ms <= started_at_ms
        || ended_at_ms.saturating_sub(started_at_ms)
            > proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS
        || conservative_end_at_ms < ended_at_ms
    {
        return None;
    }
    let digest = Sha256::digest(&bytes);
    Some(RecoveredMediaPrefix {
        object_id: recovered_prefix_object_id(object_id, &digest),
        started_at_ms,
        ended_at_ms,
        conservative_end_at_ms,
        sha256: hex::encode(digest),
        bytes,
    })
}

fn ceil_nanoseconds_to_milliseconds(nanoseconds: u64) -> Option<i64> {
    let milliseconds = nanoseconds.checked_add(999_999)?.checked_div(1_000_000)?;
    i64::try_from(milliseconds).ok()
}

fn recovered_prefix_object_id(original_object_id: Uuid, digest: &[u8]) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"proctoring-linux-fmp4-recovered-prefix-v1");
    hasher.update(original_object_id.as_bytes());
    hasher.update(digest);
    let digest = hasher.finalize();
    let mut id = [0_u8; 16];
    id.copy_from_slice(&digest[..16]);
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    Uuid::from_bytes(id)
}

fn account_recovered_media_prefix(
    session_id: Uuid,
    original_marker_path: &Path,
    mut marker: RecoveryMarker,
    prefix: RecoveredMediaPrefix,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    let content_type = marker.content_type.as_str();
    let source_id = marker.source_id.clone();
    let segment_index = marker.segment_index;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    let existing = journal
        .session_segments(session_id)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|segment| segment.registration.object_id == prefix.object_id);
    let segment = if let Some(segment) = existing {
        let registration = &segment.registration;
        let state = journal
            .segment_receipt(prefix.object_id)
            .map_err(|error| error.to_string())?
            .state;
        if segment.session_id != session_id
            || registration.source_id != source_id
            || registration.segment_index != segment_index
            || registration.started_at_ms != prefix.started_at_ms
            || registration.ended_at_ms != prefix.ended_at_ms
            || registration.content_type != content_type
            || registration.size_bytes != prefix.bytes.len() as u64
            || registration.sha256 != prefix.sha256
            || !matches!(
                state.as_str(),
                "finalized" | "uploading" | "confirmed" | "deleted"
            )
        {
            return Err("recovered Linux prefix conflicts with its journal identity".into());
        }
        segment
    } else {
        journal
            .finalize_segment(
                session_id,
                prefix.object_id,
                &source_id,
                segment_index,
                prefix.started_at_ms,
                prefix.ended_at_ms,
                content_type,
                Cursor::new(prefix.bytes.as_slice()),
            )
            .map_err(|error| format!("could not register recovered Linux prefix: {error}"))?
    };
    journal
        .record_coverage(
            session_id,
            &CoverageRange {
                source_id: source_id.clone(),
                started_at_ms: prefix.started_at_ms,
                ended_at_ms: prefix.ended_at_ms,
                state: CoverageState::Captured,
            },
        )
        .map_err(|error| format!("could not persist recovered Linux prefix coverage: {error}"))?;
    let finalized_event = serde_json::to_vec(&serde_json::json!({
        "objectId": prefix.object_id,
        "sourceId": source_id,
        "segmentIndex": segment_index,
        "startedAtMs": prefix.started_at_ms,
        "endedAtMs": prefix.ended_at_ms,
        "sha256": segment.registration.sha256,
        "storageState": "local_finalized",
        "mediaValidationState": "pending",
        "recoveredPrefixOf": marker.object_id
    }))
    .map_err(|error| error.to_string())?;
    if !journal
        .event_exists_exact(
            session_id,
            "evidence.segment_finalized",
            prefix.ended_at_ms,
            &finalized_event,
        )
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(
                session_id,
                "evidence.segment_finalized",
                prefix.ended_at_ms,
                &finalized_event,
            )
            .map_err(|error| format!("could not append recovered Linux prefix event: {error}"))?;
    }
    if prefix.conservative_end_at_ms > prefix.ended_at_ms {
        journal
            .record_coverage(
                session_id,
                &CoverageRange {
                    source_id: source_id.clone(),
                    started_at_ms: prefix.ended_at_ms,
                    ended_at_ms: prefix.conservative_end_at_ms,
                    state: CoverageState::Unavailable,
                },
            )
            .map_err(|error| {
                format!("could not persist interrupted Linux tail coverage: {error}")
            })?;
        let interrupted_event = serde_json::to_vec(&serde_json::json!({
            "objectId": marker.object_id,
            "recoveredObjectId": prefix.object_id,
            "sourceId": source_id,
            "startedAtMs": prefix.ended_at_ms,
            "endedAtMs": prefix.conservative_end_at_ms,
            "state": "unavailable",
            "partialMediaPresent": true,
            "reason": "A valid fMP4 prefix was recovered; the remaining interrupted source interval is unavailable"
        }))
        .map_err(|error| error.to_string())?;
        if !journal
            .event_exists_exact(
                session_id,
                "capture.interrupted",
                prefix.ended_at_ms,
                &interrupted_event,
            )
            .map_err(|error| error.to_string())?
        {
            journal
                .append_event_next(
                    session_id,
                    "capture.interrupted",
                    prefix.ended_at_ms,
                    &interrupted_event,
                )
                .map_err(|error| {
                    format!("could not append interrupted Linux tail event: {error}")
                })?;
        }
    }
    drop(journal);

    if marker.state != "interrupted"
        || marker.started_at_ms != Some(prefix.started_at_ms)
        || marker.ended_at_ms != Some(prefix.conservative_end_at_ms)
        || marker.partial_media_present != Some(true)
    {
        marker.state = "interrupted".into();
        marker.started_at_ms = Some(prefix.started_at_ms);
        marker.ended_at_ms = Some(prefix.conservative_end_at_ms);
        marker.partial_media_present = Some(true);
        persist_recovery_marker(original_marker_path, marker, false)?;
    }
    Ok(())
}

fn is_recoverable_interruption(
    marker: &RecoveryMarker,
    session_id: Uuid,
    object_id: Uuid,
    deadline_unix: i64,
) -> bool {
    let state_allows_recovery = match marker.state.as_str() {
        "pending" => true,
        "interrupted" => marker.partial_media_present.is_some(),
        _ => false,
    };
    let Some(origin_ns) = marker.timeline_origin_nanoseconds else {
        return false;
    };
    let checkpoint_state_is_valid = match (
        marker.media_may_have_been_accepted,
        marker.last_accepted_timestamp_exclusive_nanoseconds,
    ) {
        (Some(false), None) => true,
        (Some(true), Some(accepted_through_ns)) => {
            accepted_through_ns >= marker.first_timestamp_nanoseconds
        }
        _ => false,
    };
    state_allows_recovery
        && marker.schema_version == 2
        && checkpoint_state_is_valid
        && marker.session_id == session_id
        && marker.object_id == object_id
        && marker.recording_deadline == deadline_unix
        && !marker.source_id.trim().is_empty()
        && marker.source_id.len() <= 128
        && marker.format == "mp4"
        && matches!(marker.content_type.as_str(), "audio/mp4" | "video/mp4")
        && marker.first_timestamp_nanoseconds >= origin_ns
}

fn recovery_temp_object_id(name: &str) -> Option<Uuid> {
    let without_dot = name.strip_prefix('.')?;
    let id = without_dot
        .strip_suffix(".pending.pending.json.tmp")
        .or_else(|| without_dot.strip_suffix(".pending.json.tmp"))?;
    Uuid::parse_str(id).ok()
}

#[allow(clippy::too_many_arguments)]
fn reconcile_recovery_marker_temp(
    object_id: Uuid,
    temp_path: &Path,
    stable_path: &Path,
    session_id: Uuid,
    deadline_unix: i64,
    has_pending_media: bool,
    has_final_media: bool,
    has_journal_segment: bool,
    root: &Path,
) -> Result<bool, String> {
    let stable_bytes = match fs::read(stable_path) {
        Ok(bytes) if bytes.len() <= 64 * 1024 => bytes,
        _ => return Ok(false),
    };
    let Ok(stable_marker) = serde_json::from_slice::<RecoveryMarker>(&stable_bytes) else {
        return Ok(false);
    };
    if stable_marker.object_id != object_id
        || stable_marker.session_id != session_id
        || stable_marker.recording_deadline != deadline_unix
        || !marker_has_valid_schema2_identity(&stable_marker)
        || !stable_marker_matches_available_media(
            &stable_marker,
            has_pending_media,
            has_final_media,
            has_journal_segment,
        )
    {
        return Ok(false);
    }

    let temp_bytes = fs::read(temp_path).unwrap_or_default();
    let temp_marker = if temp_bytes.len() <= 64 * 1024 {
        serde_json::from_slice::<RecoveryMarker>(&temp_bytes).ok()
    } else {
        None
    };
    if let Some(temp_marker) = &temp_marker {
        if !same_marker_identity(&stable_marker, temp_marker) {
            return Ok(false);
        }
        if temp_marker.state == "finalized" {
            if !marker_is_valid_finalized(temp_marker, session_id, object_id, deadline_unix) {
                return Ok(false);
            }
            let media_path = if has_pending_media {
                Some(root.join(format!(".{object_id}.pending.mp4")))
            } else if has_final_media {
                Some(root.join(format!("{object_id}.mp4")))
            } else {
                None
            };
            if let Some(media_path) = media_path {
                if validate_mp4_file(&media_path).is_err() {
                    return Ok(false);
                }
            } else if stable_marker.state != "finalized"
                || marker_is_stronger_finalization(temp_marker, &stable_marker)
            {
                // Without a staged MP4, a stronger temp cannot be bound to the
                // journal row's exact interval and must remain ambiguous.
                return Ok(false);
            }
            if marker_is_stronger_finalization(temp_marker, &stable_marker) {
                fs::rename(temp_path, stable_path).map_err(|error| {
                    format!("could not promote finalized Linux recovery marker: {error}")
                })?;
                sync_recovery_directory(root)?;
                return Ok(true);
            }
        }
    }

    // The stable marker remains authoritative. Progress checkpoints are
    // persisted before the corresponding media bytes are written, so a temp
    // that did not reach atomic rename can be discarded without dropping
    // accepted media or a stronger finalized marker.
    fs::remove_file(temp_path)
        .map_err(|error| format!("could not discard stale Linux marker temp: {error}"))?;
    sync_recovery_directory(root)?;
    Ok(true)
}

fn marker_has_valid_schema2_identity(marker: &RecoveryMarker) -> bool {
    let Some(origin_ns) = marker.timeline_origin_nanoseconds else {
        return false;
    };
    marker.schema_version == 2
        && marker.object_id != Uuid::nil()
        && !marker.source_id.trim().is_empty()
        && marker.source_id.len() <= 128
        && marker.format == "mp4"
        && matches!(marker.content_type.as_str(), "audio/mp4" | "video/mp4")
        && marker.first_timestamp_nanoseconds >= origin_ns
}

fn stable_marker_matches_available_media(
    marker: &RecoveryMarker,
    has_pending_media: bool,
    has_final_media: bool,
    has_journal_segment: bool,
) -> bool {
    if has_pending_media && has_final_media {
        return false;
    }
    match marker.state.as_str() {
        "pending" => {
            is_recoverable_interruption(
                marker,
                marker.session_id,
                marker.object_id,
                marker.recording_deadline,
            ) && !has_final_media
        }
        "interrupted" => {
            is_recoverable_interruption(
                marker,
                marker.session_id,
                marker.object_id,
                marker.recording_deadline,
            ) && !has_final_media
                && marker.partial_media_present == Some(has_pending_media)
        }
        "finalized" => {
            marker_is_valid_finalized(
                marker,
                marker.session_id,
                marker.object_id,
                marker.recording_deadline,
            ) && (has_pending_media || has_final_media || has_journal_segment)
        }
        _ => false,
    }
}

fn marker_is_valid_finalized(
    marker: &RecoveryMarker,
    session_id: Uuid,
    object_id: Uuid,
    deadline_unix: i64,
) -> bool {
    let Some(origin_ns) = marker.timeline_origin_nanoseconds else {
        return false;
    };
    let Some((started_at_ms, ended_at_ms)) = marker.started_at_ms.zip(marker.ended_at_ms) else {
        return false;
    };
    marker.schema_version == 2
        && marker.state == "finalized"
        && marker.session_id == session_id
        && marker.object_id == object_id
        && marker.recording_deadline == deadline_unix
        && marker.partial_media_present == Some(false)
        && marker.media_may_have_been_accepted == Some(true)
        && marker
            .last_accepted_timestamp_exclusive_nanoseconds
            .is_some_and(|accepted| accepted >= marker.first_timestamp_nanoseconds)
        && marker_has_valid_schema2_identity(marker)
        && started_at_ms > 0
        && ended_at_ms > started_at_ms
        && ended_at_ms - started_at_ms <= 30_000
        && started_at_ms
            == marker
                .first_timestamp_nanoseconds
                .saturating_sub(origin_ns)
                .saturating_div(1_000_000)
                .min(i64::MAX as u64) as i64
                + 1
}

fn same_marker_identity(left: &RecoveryMarker, right: &RecoveryMarker) -> bool {
    left.schema_version == 2
        && right.schema_version == 2
        && left.session_id == right.session_id
        && left.object_id == right.object_id
        && left.recording_deadline == right.recording_deadline
        && left.source_id == right.source_id
        && left.segment_index == right.segment_index
        && left.first_timestamp_nanoseconds == right.first_timestamp_nanoseconds
        && left.timeline_origin_nanoseconds == right.timeline_origin_nanoseconds
        && left.format == right.format
        && left.content_type == right.content_type
}

fn marker_is_stronger_finalization(temp: &RecoveryMarker, stable: &RecoveryMarker) -> bool {
    if stable.state != "finalized" {
        return true;
    }
    temp.ended_at_ms.unwrap_or_default() > stable.ended_at_ms.unwrap_or_default()
        || temp
            .last_accepted_timestamp_exclusive_nanoseconds
            .unwrap_or_default()
            > stable
                .last_accepted_timestamp_exclusive_nanoseconds
                .unwrap_or_default()
}

fn sync_recovery_directory(root: &Path) -> Result<(), String> {
    File::open(root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync Linux recovery directory: {error}"))
}

/// Keep a crash-interrupted FFmpeg artifact as local evidence while recording
/// a conservative unavailable interval. Checkpoint loss is bounded by one
/// second of session timeline; legacy markers without that checkpoint remain
/// unresolved rather than inventing an interval.
fn account_interrupted_encoder(
    session_id: Uuid,
    marker_path: &Path,
    mut marker: RecoveryMarker,
    partial_media_present: bool,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    let Some(origin_ns) = marker.timeline_origin_nanoseconds else {
        return Err("interrupted Linux artifact has no timeline origin".into());
    };
    let started_at_ms = marker
        .first_timestamp_nanoseconds
        .saturating_sub(origin_ns)
        .saturating_div(1_000_000)
        .min(i64::MAX as u64) as i64;
    let Some(started_at_ms) = started_at_ms.checked_add(1) else {
        return Err("interrupted Linux artifact has an invalid timeline timestamp".into());
    };
    let ended_at_ms = match (
        marker.media_may_have_been_accepted,
        marker.last_accepted_timestamp_exclusive_nanoseconds,
    ) {
        (Some(false), None) => started_at_ms.checked_add(1),
        (Some(true), Some(accepted_through_ns)) => {
            let Some(conservative_end_ns) =
                accepted_through_ns.checked_add(RECOVERY_CHECKPOINT_INTERVAL_NS)
            else {
                return Err("interrupted Linux artifact has an invalid accepted timestamp".into());
            };
            let end_ms = conservative_end_ns
                .saturating_sub(origin_ns)
                .saturating_div(1_000_000)
                .min(i64::MAX as u64) as i64;
            end_ms.checked_add(1)
        }
        _ => None,
    };
    let Some(ended_at_ms) = ended_at_ms else {
        return Err("interrupted Linux artifact has an invalid coverage interval".into());
    };
    if started_at_ms <= 0 || ended_at_ms <= started_at_ms {
        return Err("interrupted Linux artifact has an invalid coverage interval".into());
    }
    let partial_media_present = marker
        .partial_media_present
        .unwrap_or(partial_media_present);
    let reason = if partial_media_present {
        "A partial MP4 was preserved locally, but the encoder stopped before finalization; this source interval is unavailable"
    } else {
        "The encoder marker has no matching MP4; this source interval is unavailable"
    };
    let payload = serde_json::to_vec(&serde_json::json!({
        "objectId": marker.object_id,
        "sourceId": marker.source_id,
        "startedAtMs": started_at_ms,
        "endedAtMs": ended_at_ms,
        "state": "unavailable",
        "partialMediaPresent": partial_media_present,
        "reason": reason
    }))
    .map_err(|error| error.to_string())?;
    {
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        journal
            .record_coverage(
                session_id,
                &CoverageRange {
                    source_id: marker.source_id.clone(),
                    started_at_ms,
                    ended_at_ms,
                    state: CoverageState::Unavailable,
                },
            )
            .map_err(|error| format!("could not persist interrupted Linux coverage: {error}"))?;
        if !journal
            .event_exists_exact(session_id, "capture.interrupted", started_at_ms, &payload)
            .map_err(|error| error.to_string())?
        {
            journal
                .append_event_next(session_id, "capture.interrupted", started_at_ms, &payload)
                .map_err(|error| format!("could not append Linux interruption event: {error}"))?;
        }
    }
    if marker.state != "interrupted"
        || marker.started_at_ms != Some(started_at_ms)
        || marker.ended_at_ms != Some(ended_at_ms)
        || marker.partial_media_present != Some(partial_media_present)
    {
        marker.state = "interrupted".into();
        marker.started_at_ms = Some(started_at_ms);
        marker.ended_at_ms = Some(ended_at_ms);
        marker.partial_media_present = Some(partial_media_present);
        persist_recovery_marker(marker_path, marker, false)?;
    }
    Ok(())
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

fn validate_fmp4_file(
    path: &Path,
    kind: proctoring_contracts::fmp4::TrackKind,
) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || !(16..=64 * 1024 * 1024).contains(&metadata.len()) {
        return Err("new fMP4 object size is outside the 64 MiB profile limit".into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    validate_fmp4_bytes(&bytes, kind).map(|_| ())
}

fn validate_fmp4_bytes(
    bytes: &[u8],
    kind: proctoring_contracts::fmp4::TrackKind,
) -> Result<proctoring_contracts::fmp4::ValidationReport, String> {
    if !(16..=MAX_RECOVERY_MEDIA_BYTES).contains(&bytes.len()) {
        return Err("new fMP4 object size is outside the 64 MiB profile limit".into());
    }
    let validation = proctoring_contracts::fmp4::inspect(bytes, kind)
        .map_err(|error| format!("staged media failed fmp4-v1 validation: {error}"))?;
    let too_long = match kind {
        proctoring_contracts::fmp4::TrackKind::Video => validation
            .duration
            .exceeds_milliseconds(proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS as u64),
        proctoring_contracts::fmp4::TrackKind::Audio => validation
            .duration
            .exceeds_milliseconds_with_aac_codec_padding(
                proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS as u64,
            ),
    };
    if too_long {
        return Err("staged media exceeds the fmp4-v1 30-second duration limit".into());
    }
    Ok(validation)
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
                || (name.ends_with(".pending.json") && !marker_is_interrupted(&entry.path()))
            {
                if !name.ends_with(".pending.mp4")
                    || !pending_media_is_interrupted(directory, &name)
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn pending_media_is_interrupted(directory: &Path, name: &str) -> bool {
    let Some(object_id) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".pending.mp4"))
    else {
        return false;
    };
    let Ok(object_id) = Uuid::parse_str(object_id) else {
        return false;
    };
    marker_is_interrupted(&directory.join(format!(".{object_id}.pending.json")))
}

fn marker_is_interrupted(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if metadata.len() > 64 * 1024 {
        return false;
    }
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RecoveryMarker>(&bytes).ok())
        .is_some_and(|marker| marker.state == "interrupted")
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

pub(super) fn audio_source_id(device_id: &str, role: AudioRole) -> String {
    let role = match role {
        AudioRole::Microphone => "microphone",
        AudioRole::SystemAudio => "systemAudio",
    };
    let source_id = format!("audio:{role}:{device_id}");
    if source_id.len() > 128 {
        crate::capture::device_source_id(&format!("audio:{role}"), device_id)
    } else {
        source_id
    }
}

fn unix_seconds() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}

fn segment_rotation_due(first_timestamp_ns: u64, now_ns: u64) -> bool {
    now_ns.saturating_sub(first_timestamp_ns) >= SEGMENT_NS
}

fn video_slot(elapsed_ns: u64) -> u64 {
    elapsed_ns
        .saturating_mul(VIDEO_FPS)
        .saturating_add(500_000_000)
        / 1_000_000_000
}

fn video_slot_fits_segment(elapsed_ns: u64) -> bool {
    let half_frame_ns = VIDEO_FRAME_DURATION_NS.div_ceil(2);
    elapsed_ns.saturating_add(half_frame_ns) < SEGMENT_NS
        && video_slot(elapsed_ns) < MAX_VIDEO_SEGMENT_UNITS
}

fn audio_packet_end_ns(timestamp_ns: u64, frames: u64, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        return timestamp_ns;
    }
    let duration_ns = (frames as u128)
        .saturating_mul(1_000_000_000)
        .checked_div(u128::from(sample_rate))
        .unwrap_or(u128::MAX)
        .min(u64::MAX as u128) as u64;
    timestamp_ns.saturating_add(duration_ns)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn scratch_dir() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("proctoring-linux-recovery-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn segment_rotation_uses_monotonic_elapsed_time() {
        assert!(!segment_rotation_due(5_000_000_000, 34_999_999_999));
        assert!(segment_rotation_due(5_000_000_000, 35_000_000_000));
        assert!(!segment_rotation_due(35_000_000_000, 5_000_000_000));
    }

    #[test]
    fn video_slot_rounding_never_admits_a_sample_past_the_segment_end() {
        assert!(video_slot_fits_segment(29_980_000_000));
        assert!(!video_slot_fits_segment(29_983_333_333));
        assert!(!video_slot_fits_segment(SEGMENT_NS));
    }

    #[test]
    fn recovered_finalized_segments_must_pass_the_same_fmp4_validation_as_new_segments() {
        let root = scratch_dir();
        let video = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
        let audio = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-audio.mp4");
        let video_path = root.join("video.mp4");
        let audio_path = root.join("audio.mp4");
        let corrupt_path = root.join("corrupt.mp4");
        fs::write(&video_path, video).unwrap();
        fs::write(&audio_path, audio).unwrap();
        fs::write(&corrupt_path, b"\0\0\0\x10ftypisom\0\0\0\0").unwrap();

        assert!(
            validate_fmp4_file(&video_path, proctoring_contracts::fmp4::TrackKind::Video).is_ok()
        );
        assert!(
            validate_fmp4_file(&audio_path, proctoring_contracts::fmp4::TrackKind::Audio).is_ok()
        );
        assert!(
            validate_fmp4_file(&corrupt_path, proctoring_contracts::fmp4::TrackKind::Video)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn top_level_boxes(bytes: &[u8]) -> Vec<([u8; 4], std::ops::Range<usize>)> {
        let mut result = Vec::new();
        let mut offset = 0;
        while offset + 8 <= bytes.len() {
            let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && offset + size <= bytes.len());
            let kind = bytes[offset + 4..offset + 8].try_into().unwrap();
            result.push((kind, offset..offset + size));
            offset += size;
        }
        assert_eq!(offset, bytes.len());
        result
    }

    fn interrupted_video_marker(session_id: Uuid, object_id: Uuid) -> RecoveryMarker {
        let mut marker = pending_marker(session_id, object_id);
        marker.last_accepted_timestamp_exclusive_nanoseconds = Some(7_000_000_000);
        marker.media_may_have_been_accepted = Some(true);
        marker
    }

    #[test]
    fn interrupted_audio_requires_checkpoint_and_preserves_missing_tail() {
        let fixture = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-audio.mp4");
        let session = Uuid::new_v4();
        let object = Uuid::new_v4();
        let mut marker = interrupted_video_marker(session, object);
        marker.source_id = "microphone:default".into();
        marker.content_type = "audio/mp4".into();
        let recover = |m: &RecoveryMarker| {
            recoverable_interrupted_media_prefix(fixture, m, session, object, m.recording_deadline)
        };
        assert!(recover(&marker).is_none());
        let path = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::write(&path, fixture).unwrap();
        let mark =
            crate::audio_recovery::AudioCheckpoint::observe(&path, marker.audio_binding(), 1000);
        std::fs::remove_file(path).unwrap();
        marker.audio_checkpoint = mark;
        let plan = recover(&marker).unwrap();
        assert_eq!(plan.ended_at_ms, plan.started_at_ms + 978);
        assert!(plan.conservative_end_at_ms > plan.ended_at_ms);
        marker.source_id = "microphone:other".into();
        assert!(recover(&marker).is_none());
    }

    #[test]
    fn interrupted_video_recovers_first_complete_fragment_and_ignores_truncated_second() {
        let fixture = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
        let boxes = top_level_boxes(fixture);
        let moofs = boxes
            .iter()
            .filter(|entry| entry.0 == *b"moof")
            .map(|(_, range)| range.clone())
            .collect::<Vec<_>>();
        let mdats = boxes
            .iter()
            .filter(|entry| entry.0 == *b"mdat")
            .map(|(_, range)| range.clone())
            .collect::<Vec<_>>();
        assert!(moofs.len() >= 2 && mdats.len() >= 2);
        let first_fragment_end = mdats[0].end;
        let partial_second_mdat_end = mdats[1].start + 8 + (mdats[1].len() - 8) / 2;
        let interrupted = [
            &fixture[..first_fragment_end],
            &fixture[moofs[1].start..partial_second_mdat_end],
        ]
        .concat();
        let preserved_copy = interrupted.clone();
        let session_id = Uuid::new_v4();
        let original_object_id = Uuid::new_v4();
        let marker = interrupted_video_marker(session_id, original_object_id);

        let recovered = recoverable_interrupted_media_prefix(
            &interrupted,
            &marker,
            session_id,
            original_object_id,
            marker.recording_deadline,
        )
        .expect("the first complete fragment should be recoverable");

        assert_eq!(interrupted, preserved_copy);
        assert_eq!(recovered.bytes.len(), first_fragment_end);
        assert!(validate_fmp4_bytes(
            &recovered.bytes,
            proctoring_contracts::fmp4::TrackKind::Video
        )
        .is_ok());
        assert!(recovered.ended_at_ms > recovered.started_at_ms);
        assert!(recovered.conservative_end_at_ms >= recovered.ended_at_ms);
        let retried = recoverable_interrupted_media_prefix(
            &interrupted,
            &marker,
            session_id,
            original_object_id,
            marker.recording_deadline,
        )
        .unwrap();
        assert_eq!(recovered.object_id, retried.object_id);
        assert_eq!(recovered.sha256, retried.sha256);
    }

    #[test]
    fn interrupted_video_without_a_complete_fragment_pair_stays_unavailable() {
        let fixture = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
        let boxes = top_level_boxes(fixture);
        let moof = boxes
            .iter()
            .find(|entry| entry.0 == *b"moof")
            .unwrap()
            .1
            .clone();
        let mdat = boxes
            .iter()
            .find(|entry| entry.0 == *b"mdat")
            .unwrap()
            .1
            .clone();
        let truncated_mdat_end = mdat.start + 8 + 8;
        let interrupted = [
            &fixture[..moof.end],
            &fixture[mdat.start..truncated_mdat_end],
        ]
        .concat();
        let session_id = Uuid::new_v4();
        let original_object_id = Uuid::new_v4();
        let marker = interrupted_video_marker(session_id, original_object_id);

        assert!(recoverable_interrupted_media_prefix(
            &interrupted,
            &marker,
            session_id,
            original_object_id,
            marker.recording_deadline,
        )
        .is_none());
        assert!(proctoring_contracts::fmp4::recoverable_prefix(
            &interrupted,
            proctoring_contracts::fmp4::TrackKind::Video
        )
        .is_err());
    }

    #[test]
    fn audio_packet_rotation_uses_packet_end_at_window_boundary() {
        let segment_start = 1_000_000_000;
        let before_boundary = audio_packet_end_ns(30_980_000_000, 480, 48_000);
        let across_boundary = audio_packet_end_ns(30_995_000_000, 480, 48_000);
        assert!(!segment_rotation_due(segment_start, before_boundary));
        assert!(segment_rotation_due(segment_start, across_boundary));
    }

    #[test]
    fn idle_liveness_emits_bounded_non_overlapping_ranges_and_resets_on_sample() {
        let mut liveness = SourceLiveness::new(1_000_000_000);
        assert!(liveness.next_idle_range(3_999_999_999).is_none());
        let first = liveness.next_idle_range(4_000_000_000).unwrap();
        assert_eq!(first.0, 1_000_000_000);
        assert_eq!(first.1, 4_000_000_000);
        assert_eq!(first.2, CoverageState::Unavailable);
        liveness.reported_until_ns = first.1;

        let second = liveness.next_idle_range(7_000_000_000).unwrap();
        assert_eq!(second.0, first.1);
        assert_eq!(second.1, 7_000_000_000);
        liveness.reported_until_ns = second.1;
        liveness.last_activity_ns = second.1;
        liveness.has_sample = true;

        let after_sample = liveness.next_idle_range(10_000_000_000).unwrap();
        assert_eq!(after_sample.0, second.1);
        assert_eq!(after_sample.1, 10_000_000_000);
        assert_eq!(after_sample.2, CoverageState::Gap);
    }

    fn pending_marker(session_id: Uuid, object_id: Uuid) -> RecoveryMarker {
        RecoveryMarker {
            schema_version: 2,
            session_id,
            source_id: "camera:primary".into(),
            object_id,
            segment_index: 0,
            first_timestamp_nanoseconds: 5_000_000_000,
            timeline_origin_nanoseconds: Some(1_000_000_000),
            last_accepted_timestamp_exclusive_nanoseconds: None,
            audio_checkpoint: None,
            partial_media_present: None,
            media_may_have_been_accepted: Some(false),
            recording_deadline: 2_000_000_000,
            format: "mp4".into(),
            content_type: "video/mp4".into(),
            state: "pending".into(),
            started_at_ms: None,
            ended_at_ms: None,
        }
    }

    fn marker_path(root: &Path, object_id: Uuid) -> PathBuf {
        root.join(format!(".{object_id}.pending.json"))
    }

    fn marker_temp_path(path: &Path) -> PathBuf {
        path.with_extension("pending.json.tmp")
    }

    #[test]
    fn marker_only_interruption_records_point_and_advances_session_timeline() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let object_id = Uuid::new_v4();
        let evidence_root = scratch.join("evidence");
        let staging = evidence_root
            .join("native-capture")
            .join(session_id.to_string());
        fs::create_dir_all(&staging).unwrap();
        let journal = Arc::new(Mutex::new(
            Journal::open_with_media_root(scratch.join("journal.sqlite3"), scratch.join("media"))
                .unwrap(),
        ));
        journal.lock().unwrap().admit(session_id, 100, 200).unwrap();
        let stable_path = marker_path(&staging, object_id);
        persist_recovery_marker(&stable_path, pending_marker(session_id, object_id), true).unwrap();

        let offset_ns = LinuxEvidenceRecorder::reconcile_session_staging(
            session_id,
            2_000_000_000,
            &evidence_root,
            &journal,
        )
        .unwrap();

        assert_eq!(offset_ns, 4_002_000_000);
        let coverage = journal.lock().unwrap().coverage_ranges(session_id).unwrap();
        assert_eq!(coverage.len(), 1);
        assert_eq!(coverage[0].source_id, "camera:primary");
        assert_eq!(coverage[0].started_at_ms, 4_001);
        assert_eq!(coverage[0].ended_at_ms, 4_002);
        assert_eq!(coverage[0].state, CoverageState::Unavailable);
        let recovered: RecoveryMarker =
            serde_json::from_slice(&fs::read(&stable_path).unwrap()).unwrap();
        assert_eq!(recovered.state, "interrupted");
        assert_eq!(recovered.partial_media_present, Some(false));
        assert!(stable_path.exists());
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn stale_partial_marker_temp_is_removed_only_with_valid_stable_binding() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let object_id = Uuid::new_v4();
        let stable = marker_path(&scratch, object_id);
        persist_recovery_marker(&stable, pending_marker(session_id, object_id), true).unwrap();
        let temp = marker_temp_path(&stable);
        fs::write(&temp, b"{partial").unwrap();

        assert!(reconcile_recovery_marker_temp(
            object_id,
            &temp,
            &stable,
            session_id,
            2_000_000_000,
            false,
            false,
            false,
            &scratch,
        )
        .unwrap());
        assert!(!temp.exists());
        assert!(stable.exists());

        let conflicting_temp = marker_temp_path(&stable);
        let conflicting = pending_marker(session_id, Uuid::new_v4());
        fs::write(&conflicting_temp, serde_json::to_vec(&conflicting).unwrap()).unwrap();
        assert!(!reconcile_recovery_marker_temp(
            object_id,
            &conflicting_temp,
            &stable,
            session_id,
            2_000_000_000,
            false,
            false,
            false,
            &scratch,
        )
        .unwrap());
        assert!(conflicting_temp.exists());
        fs::remove_file(&conflicting_temp).unwrap();

        let unbound_temp = marker_temp_path(&stable);
        fs::write(&unbound_temp, b"{partial").unwrap();
        assert!(!reconcile_recovery_marker_temp(
            object_id,
            &unbound_temp,
            &scratch.join("missing-stable-marker"),
            session_id,
            2_000_000_000,
            false,
            false,
            false,
            &scratch,
        )
        .unwrap());
        assert!(unbound_temp.exists());
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn valid_finalized_temp_is_promoted_for_the_matching_pending_media() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let object_id = Uuid::new_v4();
        let stable = marker_path(&scratch, object_id);
        persist_recovery_marker(&stable, pending_marker(session_id, object_id), true).unwrap();
        let temp = marker_temp_path(&stable);
        let pending_media = scratch.join(format!(".{object_id}.pending.mp4"));
        let mut mp4 = vec![0_u8; 16];
        mp4[4..8].copy_from_slice(b"ftyp");
        fs::write(&pending_media, mp4).unwrap();
        let mut finalized = pending_marker(session_id, object_id);
        finalized.last_accepted_timestamp_exclusive_nanoseconds = Some(6_000_000_000);
        finalized.media_may_have_been_accepted = Some(true);
        finalized.partial_media_present = Some(false);
        finalized.state = "finalized".into();
        finalized.started_at_ms = Some(4_001);
        finalized.ended_at_ms = Some(5_001);
        fs::write(&temp, serde_json::to_vec(&finalized).unwrap()).unwrap();

        assert!(reconcile_recovery_marker_temp(
            object_id,
            &temp,
            &stable,
            session_id,
            2_000_000_000,
            true,
            false,
            false,
            &scratch,
        )
        .unwrap());
        let promoted: RecoveryMarker = serde_json::from_slice(&fs::read(&stable).unwrap()).unwrap();
        assert_eq!(promoted.state, "finalized");
        assert!(!temp.exists());
        assert!(pending_media.exists());
        fs::remove_dir_all(scratch).unwrap();
    }
}
