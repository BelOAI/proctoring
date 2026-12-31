//! Publishes the recording's own media only while a scoped reviewer lease exists.
use crate::participant_error::ParticipantError;
use crate::{
    auth, live_publisher,
    recording_preview::{Thumbnail, VideoView},
};
use livekit::{
    options::TrackPublishOptions,
    prelude::{
        ConnectionQuality, ConnectionState, LocalAudioTrack, LocalTrack, LocalVideoTrack, Room,
        RoomOptions, TrackSource,
    },
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
        video_frame::{I420Buffer, VideoFrame, VideoRotation},
        video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution},
    },
};
use proctoring_client_core::live_audio::{
    LiveAudioFrameAssembler, PcmSampleFormat, TimedMonoFrame,
};
use proctoring_client_core::FailureReason;
use proctoring_contracts::LiveMediaSource as Kind;
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager, State};
use uuid::Uuid;

const DEMAND_POLL: Duration = Duration::from_secs(2);
const LEASE_RENEWAL: Duration = Duration::from_secs(12);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
// A single profile for all video sources of this publication. No changes
// to encoder inputs, audio pacing, analysis permissions or evidence events.
#[derive(Default, Clone, Copy)]
struct LiveVideo {
    level: u8,
    bad: u8,
    good: u8,
}

impl LiveVideo {
    // Called at most twice per second, regardless of camera count.
    fn observe(&mut self, device: bool, link: ConnectionQuality) {
        if device || matches!(link, ConnectionQuality::Poor | ConnectionQuality::Lost) {
            self.good = 0;
            self.bad += 1;
            if self.bad >= 3 {
                self.level = (self.level + 1).min(3);
                self.bad = 0;
            }
        } else {
            self.bad = 0;
            self.good += 1;
            if self.good >= 10 {
                self.level = self.level.saturating_sub(1);
                self.good = 0;
            }
        }
    }

    fn profile(self) -> (Duration, u32) {
        let (ms, edge) = match self.level {
            0 => (125, 640),
            1 => (250, 640),
            2 => (375, 480),
            _ => (500, 320),
        };
        (Duration::from_millis(ms), edge)
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    pub id: String,
    pub kind: Kind,
}

#[derive(Clone, Default)]
pub(crate) struct ReviewerLive {
    active: Arc<Mutex<Option<Arc<Recording>>>>,
    publisher: Arc<tokio::sync::Mutex<()>>,
}

struct Recording {
    session: Uuid,
    id: String,
    policy: crate::live_policy::RecordingPolicy,
    demand_check: tokio::sync::Mutex<()>,
    state: Mutex<RecordingState>,
}

struct RecordingState {
    live_video: LiveVideo,
    enabled: bool,
    finished: bool,
    generation: u64,
    status: Status,
    sources: Vec<Source>,
    buffers: HashMap<String, Buffer>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    state: &'static str,
    recording_id: Option<String>,
    required: Option<bool>,
    session_required: bool,
    can_publish: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<FailureReason>,
    tracks: Vec<TrackLabel>,
}

#[derive(Clone, Serialize)]
struct TrackLabel {
    id: String,
    kind: Kind,
    number: usize,
}

enum Buffer {
    Video {
        last: Option<Instant>,
        latest: Option<Thumbnail>,
    },
    Audio {
        assembler: LiveAudioFrameAssembler,
        frames: VecDeque<TimedMonoFrame>,
    },
}

impl Buffer {
    fn new(kind: Kind) -> Self {
        match kind {
            Kind::ScreenShare | Kind::Camera => Self::Video {
                last: None,
                latest: None,
            },
            _ => Self::Audio {
                assembler: LiveAudioFrameAssembler::default(),
                frames: VecDeque::new(),
            },
        }
    }
}

impl ReviewerLive {
    pub fn arm(
        &self,
        app: AppHandle,
        session: Uuid,
        id: String,
        sources: Vec<Source>,
        settings: crate::live_policy::LiveSettings,
    ) {
        let crate::live_policy::LiveSettings { enabled, policy } = settings;
        let recording = Arc::new(Recording {
            session,
            demand_check: tokio::sync::Mutex::new(()),
            state: Mutex::new(RecordingState {
                enabled,
                finished: false,
                generation: 0,
                live_video: LiveVideo::default(),
                sources,
                buffers: HashMap::new(),
                status: Status {
                    recording_id: Some(id.clone()),
                    session_required: policy.required,
                    can_publish: policy.can_publish,
                    ..waiting(enabled)
                },
            }),
            policy,
            id,
        });
        if let Ok(mut active) = self.active.lock() {
            if let Some(previous) = active.replace(recording.clone()) {
                previous.finish();
            }
        } else {
            return;
        }
        tauri::async_runtime::spawn(run(app, recording, self.publisher.clone()));
    }

    fn recording(&self, id: &str) -> Option<Arc<Recording>> {
        self.active
            .try_lock()
            .ok()?
            .as_ref()
            .filter(|value| value.id == id)
            .cloned()
    }

    pub fn is_managed(&self, id: &str) -> bool {
        self.active
            .lock()
            .ok()
            .and_then(|active| active.as_ref().map(|recording| recording.id == id))
            .unwrap_or(false)
    }

    #[cfg(target_os = "linux")]
    pub fn update_displays(&self, id: &str, displays: &[String]) {
        let Some(recording) = self.active.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|recording| recording.id == id)
                .cloned()
        }) else {
            return;
        };
        if let Ok(mut state) = recording.state.lock() {
            if state.finished
                || state
                    .sources
                    .iter()
                    .filter(|source| source.kind == Kind::ScreenShare)
                    .map(|source| &source.id)
                    .eq(displays)
            {
                return;
            }
            state
                .sources
                .retain(|source| source.kind != Kind::ScreenShare);
            state.sources.splice(
                0..0,
                displays.iter().map(|id| Source {
                    id: id.clone(),
                    kind: Kind::ScreenShare,
                }),
            );
            state.generation = state.generation.wrapping_add(1);
            state.buffers.clear();
            state.status = Status {
                recording_id: Some(id.to_owned()),
                required: state.status.required,
                session_required: recording.policy.required,
                can_publish: recording.policy.can_publish,
                ..waiting(state.enabled)
            };
        };
    }

    pub fn stop_capture(&self, id: &str) {
        if let Ok(current) = self.active.lock() {
            if let Some(current) = current.as_ref().filter(|current| current.id == id) {
                current.finish();
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn subscribed(&self, id: &str, source: &str) -> bool {
        self.recording(id).is_some_and(|recording| {
            recording
                .state
                .try_lock()
                .is_ok_and(|state| state.buffers.contains_key(source))
        })
    }

    pub fn video(&self, id: &str, source: &str, view: VideoView<'_>) {
        let Some(recording) = self.recording(id) else {
            return;
        };
        let now = Instant::now();
        let (generation, edge) = {
            let Ok(mut control) = recording.state.try_lock() else {
                return;
            };
            let (interval, edge) = control.live_video.profile();
            let Some(Buffer::Video { last, .. }) = control.buffers.get_mut(source) else {
                return;
            };
            if last.is_some_and(|time| now.duration_since(time) < interval) {
                return;
            }
            *last = Some(now);
            (control.generation, edge)
        };
        let Some(frame) = view.resize(edge) else {
            return;
        };
        if let Ok(mut control) = recording.state.try_lock() {
            if control.generation == generation {
                if let Some(Buffer::Video { latest, .. }) = control.buffers.get_mut(source) {
                    *latest = Some(frame);
                }
            }
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub fn audio(
        &self,
        id: &str,
        source: &str,
        timestamp: u64,
        rate: u32,
        channels: u16,
        bits: u16,
        format: PcmSampleFormat,
        align: u32,
        bytes: &[u8],
    ) {
        let Some(recording) = self.recording(id) else {
            return;
        };
        let Ok(mut state) = recording.state.try_lock() else {
            return;
        };
        let Some(Buffer::Audio { assembler, frames }) = state.buffers.get_mut(source) else {
            return;
        };
        if let Ok(new) = assembler.push(timestamp, rate, channels, bits, format, align, bytes) {
            frames.extend(new);
            while frames.len() > 12 {
                frames.pop_front();
            }
        }
    }
}

impl Recording {
    // A lost viewer or publisher lease ends only this publication. The
    // recorder and its archive stay active while demand is checked again.
    fn clear_publication(&self, generation: u64) {
        if let Ok(mut state) = self.state.lock() {
            if state.generation == generation {
                state.buffers.clear();
            }
        }
    }

    fn finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.finished = true;
            state.enabled = false;
            state.generation = state.generation.wrapping_add(1);
            state.buffers.clear();
            state.status = waiting(false);
        }
    }

    fn allowed(&self, generation: u64) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.enabled && !state.finished && state.generation == generation)
    }

    async fn check_requirement(&self, generation: u64) -> Result<bool, String> {
        let _check = self.demand_check.lock().await;
        self.query_requirement(generation).await
    }

    // Callers hold demand_check so a stop decision and the polling loop cannot
    // apply responses to this recording out of order.
    async fn query_requirement(&self, generation: u64) -> Result<bool, String> {
        if !self.allowed(generation) {
            return Err("The recording changed before live sharing could be checked.".into());
        }
        let requirement = live_publisher::reviewer_requested(self.session).await;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "Live sharing status is unavailable.")?;
        if state.finished || state.generation != generation {
            return Err("The recording changed before live sharing could be checked.".into());
        }
        match &requirement {
            Ok(required) => state.status.required = Some(*required),
            // An unavailable server cannot clear a mandatory request or confirm
            // that disabling live viewing is now allowed.
            Err(_) if state.status.required != Some(true) => state.status.required = None,
            Err(_) => {}
        }
        requirement
    }

    fn report(
        &self,
        generation: u64,
        status: &'static str,
        message: impl Into<String>,
        tracks: Vec<TrackLabel>,
    ) {
        if let Ok(mut state) = self.state.lock() {
            if state.generation == generation && !state.finished {
                state.status = Status {
                    state: status,
                    recording_id: Some(self.id.clone()),
                    required: state.status.required,
                    session_required: self.policy.required,
                    can_publish: self.policy.can_publish,
                    message: message.into(),
                    reason: (status == "failed").then_some(FailureReason::SharingFailed),
                    tracks,
                };
            }
        }
    }
}

fn waiting(enabled: bool) -> Status {
    Status {
        state: if enabled { "waiting" } else { "disabled" },
        message: if enabled {
            "Waiting for a live-view request from an authorized proctor."
        } else {
            "Live sharing is off for this recording."
        }
        .into(),
        ..Status::default()
    }
}

#[tauri::command]
pub(crate) fn reviewer_live_status(live: State<'_, ReviewerLive>) -> Result<Status, String> {
    let state = live
        .active
        .lock()
        .map_err(|_| "Live sharing status is unavailable.")?;
    state.as_ref().map_or(
        Ok(Status {
            state: "idle",
            ..Status::default()
        }),
        |recording| {
            recording
                .state
                .lock()
                .map(|value| value.status.clone())
                .map_err(|_| "Live sharing status is unavailable.".into())
        },
    )
}

#[tauri::command]
pub(crate) async fn set_reviewer_live(
    app: AppHandle,
    live: State<'_, ReviewerLive>,
    recording_id: String,
    enabled: bool,
) -> Result<Status, ParticipantError> {
    let recording = live
        .active
        .lock()
        .map_err(|_| "Live sharing status is unavailable.")?
        .as_ref()
        .filter(|recording| recording.id == recording_id)
        .cloned()
        .ok_or_else(|| {
            ParticipantError::new(
                FailureReason::RecordingChanged,
                "The recording changed before live sharing could be updated.",
            )
        })?;
    if capture_is_recording(&app, &recording_id) != Some(true) {
        return Err("Live sharing requires the active recording.".into());
    }

    let _check = recording.demand_check.lock().await;
    let generation = {
        let state = recording
            .state
            .lock()
            .map_err(|_| "Live sharing status is unavailable.")?;
        if state.finished {
            return Err(ParticipantError::new(
                FailureReason::RecordingChanged,
                "The recording already ended.",
            ));
        }
        state.check_session_permission(enabled)?;
        if state.enabled == enabled {
            return Ok(state.status.clone());
        }
        state.generation
    };
    if !enabled {
        recording
            .query_requirement(generation)
            .await
            .map_err(|_| "Could not verify whether the server still requires live sharing.")?;
    }
    if capture_is_recording(&app, &recording_id) != Some(true) {
        return Err(ParticipantError::new(
            FailureReason::RecordingChanged,
            "The recording changed before live sharing could be updated.",
        ));
    }
    let mut state = recording
        .state
        .lock()
        .map_err(|_| "Live sharing status is unavailable.")?;
    if state.finished || state.generation != generation {
        return Err(ParticipantError::new(
            FailureReason::RecordingChanged,
            "The recording changed before live sharing could be updated.",
        ));
    }
    state.set_enabled(recording_id, enabled)
}

impl RecordingState {
    fn check_session_permission(&self, enabled: bool) -> Result<(), ParticipantError> {
        if !enabled && self.status.session_required {
            return Err(ParticipantError::new(
                FailureReason::LiveRequired,
                "Live sharing is required for this session.",
            ));
        }
        if enabled && !self.status.can_publish {
            return Err("This session does not allow live viewing.".into());
        }
        Ok(())
    }

    fn set_enabled(
        &mut self,
        recording_id: String,
        enabled: bool,
    ) -> Result<Status, ParticipantError> {
        self.check_session_permission(enabled)?;
        if !enabled && self.status.required != Some(false) {
            return Err(ParticipantError::new(
                FailureReason::LiveRequestRequired,
                "The server requires live sharing while the proctor’s request is active.",
            ));
        }
        self.generation = self.generation.wrapping_add(1);
        self.enabled = enabled;
        self.buffers.clear();
        self.status = Status {
            recording_id: Some(recording_id),
            session_required: self.status.session_required,
            can_publish: self.status.can_publish,
            ..waiting(enabled)
        };
        Ok(self.status.clone())
    }
}

// None means the native recorder is starting this exact recording.
fn capture_is_recording(app: &AppHandle, recording_id: &str) -> Option<bool> {
    #[cfg(target_os = "macos")]
    let current = app
        .state::<crate::macos_capture_runtime::MacCaptureState>()
        .status()
        .ok()?;
    #[cfg(target_os = "linux")]
    let current = crate::linux_capture::linux_recording_status(app.state()).ok()?;
    #[cfg(target_os = "windows")]
    let current = crate::windows_capture::windows_recording_status(app.state()).ok()?;
    if current.recording_id.as_deref() != Some(recording_id) {
        return Some(false);
    }
    match current.state.as_ref() {
        "starting" => None,
        "recording" => Some(true),
        _ => Some(false),
    }
}

async fn run(app: AppHandle, recording: Arc<Recording>, publisher: Arc<tokio::sync::Mutex<()>>) {
    loop {
        let Some((enabled, finished, generation)) = recording
            .state
            .lock()
            .ok()
            .map(|state| (state.enabled, state.finished, state.generation))
        else {
            return;
        };
        if finished || capture_is_recording(&app, &recording.id) == Some(false) {
            recording.finish();
            return;
        }
        if enabled && capture_is_recording(&app, &recording.id) == Some(true) {
            match recording.check_requirement(generation).await {
                Ok(true) if recording.allowed(generation) => {
                    // Let the previous recording finish removing its lease and
                    // consents before a continuation can publish in this session.
                    let _exclusive = publisher.lock().await;
                    if !recording.allowed(generation)
                        || capture_is_recording(&app, &recording.id) != Some(true)
                    {
                        continue;
                    }
                    recording.report(
                        generation,
                        "starting",
                        "Connecting all authorized recording sources to the proctor.",
                        Vec::new(),
                    );
                    let result = publish_requested(&app, &recording, generation).await;
                    if let Err(message) = result {
                        recording.report(generation, "failed", message, Vec::new());
                    } else {
                        let status = waiting(true);
                        recording.report(generation, status.state, status.message, Vec::new());
                    }
                }
                Ok(false) => {
                    let status = waiting(true);
                    recording.report(generation, status.state, status.message, Vec::new());
                }
                Err(message) => recording.report(generation, "failed", message, Vec::new()),
                _ => {}
            }
        }
        tokio::time::sleep(DEMAND_POLL).await;
    }
}

fn consent_source(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::ScreenShare => None,
        Kind::Camera => Some("camera"),
        Kind::Microphone => Some("microphone"),
        Kind::SystemAudio => Some("system_audio"),
    }
}

async fn publish_requested(
    app: &AppHandle,
    recording: &Recording,
    generation: u64,
) -> Result<(), String> {
    let session = recording.session;
    let capabilities = auth::fetch_session_capabilities(session).await?;
    if crate::live_policy::RecordingPolicy::from_capabilities(&capabilities)? != recording.policy {
        return Err("Live viewing could not resume because the session rules changed.".into());
    }
    let policy = capabilities.live_media_policy;
    let roster = recording
        .state
        .lock()
        .map_err(|_| "Live sharing status is unavailable.")?
        .sources
        .clone();
    if roster.len() > 32 {
        return Err("Too many recording sources for a single live view.".into());
    }
    let mut sources = Vec::new();
    let mut consented = Vec::new();
    let lease = Uuid::new_v4();
    let mut grant_requested = false;
    let result = async {
        for source in roster
            .iter()
            .filter(|source| policy.allowed_sources.contains(&source.kind))
        {
            if !recording.allowed(generation) {
                return Ok(());
            }
            if let Some(consent) = consent_source(source.kind) {
                if !consented.contains(&consent) {
                    consented.push(consent);
                    live_publisher::consent_request(session, consent, Some(policy.version)).await?;
                }
            }
            sources.push(source);
        }
        if sources.is_empty() {
            return Err("This session does not allow live viewing of the recorded devices.".into());
        }
        if !recording.allowed(generation) {
            return Ok(());
        }
        // The grant endpoint rechecks viewer demand and session permissions.
        grant_requested = true;
        let grant = live_publisher::request_publisher_grant(session, lease, false).await?;
        if !covers_sources(&grant.publish_sources, &sources) {
            return Err(
                "The publisher grant no longer covers the authorized recording sources.".into(),
            );
        }
        if !recording.allowed(generation) {
            return Ok(());
        }
        let mut options = RoomOptions::default();
        options.auto_subscribe = false;
        let (room, events) = tokio::time::timeout(
            IO_TIMEOUT,
            Room::connect(&grant.livekit_url, grant.token.as_str(), options),
        )
        .await
        .map_err(|_| "The live room connection timed out.")?
        .map_err(|_| "Could not connect to the live room.")?;
        drop(events);
        let result = publish_tracks(app, recording, generation, &room, &sources, &grant).await;
        let _ = tokio::time::timeout(IO_TIMEOUT, room.close()).await;
        result
    }
    .await;
    recording.clear_publication(generation);
    if grant_requested {
        let _ = live_publisher::release_publisher_lease(session, lease).await;
    }
    for source in consented {
        let _ = live_publisher::consent_request(session, source, None).await;
    }
    result
}

enum Track {
    Video(NativeVideoSource),
    Audio(NativeAudioSource),
}

fn covers_sources(granted: &[String], sources: &[&Source]) -> bool {
    sources.iter().all(|source| {
        granted
            .iter()
            .any(|kind| kind == source.kind.livekit_name())
    })
}

fn check_transport(
    connection: ConnectionState,
    expires_at: i64,
    now: SystemTime,
) -> Result<(), String> {
    // Never enqueue frames while the SDK reconnects under an old grant.
    // The outer loop checks demand and policy again and obtains a fresh lease.
    if connection != ConnectionState::Connected
        || now
            .duration_since(UNIX_EPOCH)
            .map_or(true, |time| time.as_secs() as i64 >= expires_at)
    {
        return Err("The live room lost its connection or its lease expired.".into());
    }
    Ok(())
}

fn label(kind: Kind) -> (&'static str, TrackSource) {
    match kind {
        Kind::ScreenShare => ("Display", TrackSource::Screenshare),
        Kind::Camera => ("Camera", TrackSource::Camera),
        Kind::Microphone => ("Microphone", TrackSource::Microphone),
        Kind::SystemAudio => ("System audio", TrackSource::ScreenshareAudio),
    }
}

async fn publish_tracks(
    app: &AppHandle,
    recording: &Recording,
    generation: u64,
    room: &Room,
    sources: &[&Source],
    grant: &live_publisher::PublisherGrant,
) -> Result<(), String> {
    let mut tracks = Vec::new();
    let mut labels = Vec::new();
    let mut ordinals = HashMap::new();
    for source in sources {
        check_transport(room.connection_state(), grant.expires_at, SystemTime::now())?;
        if !recording.allowed(generation) {
            return Ok(());
        }
        let (prefix, source_type) = label(source.kind);
        let ordinal = ordinals.entry(source.kind).or_insert(0);
        *ordinal += 1;
        let name = format!("{prefix} {ordinal}");
        let (track, local) = match source.kind {
            Kind::ScreenShare | Kind::Camera => {
                let video = NativeVideoSource::new(
                    VideoResolution {
                        width: 640,
                        height: 360,
                    },
                    source.kind == Kind::ScreenShare,
                );
                let local = LocalVideoTrack::create_video_track(
                    &name,
                    RtcVideoSource::Native(video.clone()),
                );
                (Track::Video(video), LocalTrack::Video(local))
            }
            _ => {
                let audio = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0);
                let local = LocalAudioTrack::create_audio_track(
                    &name,
                    RtcAudioSource::Native(audio.clone()),
                );
                (Track::Audio(audio), LocalTrack::Audio(local))
            }
        };
        tokio::time::timeout(
            IO_TIMEOUT,
            room.local_participant().publish_track(
                local,
                TrackPublishOptions {
                    source: source_type,
                    stream: name.clone(),
                    simulcast: false,
                    ..Default::default()
                },
            ),
        )
        .await
        .map_err(|_| format!("Timed out publishing {name}."))?
        .map_err(|_| format!("Could not publish {name}."))?;
        tracks.push((source.id.clone(), track));
        labels.push(TrackLabel {
            id: source.id.clone(),
            kind: source.kind,
            number: *ordinal,
        });
    }
    {
        let mut state = recording
            .state
            .lock()
            .map_err(|_| "Live sharing status is unavailable.")?;
        if state.generation != generation || !state.enabled {
            return Ok(());
        }
        state.live_video = LiveVideo::default();
        state.buffers = sources
            .iter()
            .map(|source| (source.id.clone(), Buffer::new(source.kind)))
            .collect();
    }
    recording.report(
        generation,
        "publishing",
        "Live sharing is active for these recording sources.",
        labels,
    );
    let mut next_sample = Instant::now();
    let mut next_demand = Instant::now() + DEMAND_POLL;
    let mut next_renewal = Instant::now() + LEASE_RENEWAL;
    let mut expires_at = grant.expires_at;
    while recording.allowed(generation) && capture_is_recording(app, &recording.id) == Some(true) {
        check_transport(room.connection_state(), expires_at, SystemTime::now())?;
        if Instant::now() >= next_sample {
            let link = room.local_participant().connection_quality();
            let device = crate::analysis_budget::live_pressure();
            if let Ok(mut state) = recording.state.lock() {
                if state.generation != generation {
                    return Ok(());
                }
                let previous = state.live_video.level;
                state.live_video.observe(device, link);
                if previous != state.live_video.level {
                    tracing::debug!(
                        device,
                        ?link,
                        level = state.live_video.level,
                        "live video profile changed"
                    );
                }
            }
            next_sample = Instant::now() + Duration::from_millis(500);
        }
        if Instant::now() >= next_demand {
            if !recording.check_requirement(generation).await? {
                return Ok(());
            }
            next_demand = Instant::now() + DEMAND_POLL;
        }
        if Instant::now() >= next_renewal {
            let renewed =
                live_publisher::request_publisher_grant(recording.session, grant.lease_id, true)
                    .await?;
            if renewed.room != grant.room
                || renewed.livekit_url != grant.livekit_url
                || !covers_sources(&renewed.publish_sources, sources)
            {
                return Err("The live-view authorization changed.".into());
            }
            expires_at = renewed.expires_at;
            next_renewal = Instant::now() + LEASE_RENEWAL;
        }
        for (id, track) in &tracks {
            // Lease renewal, demand and previous audio sends can all await.
            check_transport(room.connection_state(), expires_at, SystemTime::now())?;
            if !recording.allowed(generation) {
                return Ok(());
            }
            match track {
                Track::Video(track) => {
                    let frame = recording.state.lock().ok().and_then(|mut state| {
                        match state.buffers.get_mut(id)? {
                            Buffer::Video { latest, .. } => latest.take(),
                            _ => None,
                        }
                    });
                    if let Some(frame) = frame {
                        let frame = VideoFrame::new(VideoRotation::VideoRotation0, convert(frame));
                        if recording.allowed(generation) {
                            track.capture_frame(&frame);
                        }
                    }
                }
                Track::Audio(track) => {
                    let frame = recording.state.lock().ok().and_then(|mut state| {
                        match state.buffers.get_mut(id)? {
                            Buffer::Audio { frames, .. } => frames.pop_front(),
                            _ => None,
                        }
                    });
                    if let Some(frame) = frame {
                        if !recording.allowed(generation) {
                            return Ok(());
                        }
                        let audio = AudioFrame {
                            data: Cow::Borrowed(&frame.samples),
                            sample_rate: 48_000,
                            num_channels: 1,
                            samples_per_channel: 480,
                        };
                        let _ = tokio::time::timeout(
                            Duration::from_millis(100),
                            track.capture_frame(&audio),
                        )
                        .await;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

fn convert(frame: Thumbnail) -> I420Buffer {
    let width = frame.width.max(2) & !1;
    let height = frame.height.max(2) & !1;
    let mut buffer = I420Buffer::new_black(width, height);
    let (ys, us, vs) = buffer.strides();
    let (luma, u, v) = buffer.data_mut();
    // Even dimensions need no resampling. Precompute odd-width offsets
    // once instead of performing a division for every output pixel.
    let columns: Vec<_> = (0..width as usize)
        .map(|x| x * frame.width as usize / width as usize * 3)
        .collect();
    for y in 0..height as usize {
        let row = y * frame.height as usize / height as usize * frame.width as usize * 3;
        for (x, &column) in columns.iter().enumerate() {
            let offset = row + column;
            let r = frame.rgb[offset] as i32;
            let g = frame.rgb[offset + 1] as i32;
            let b = frame.rgb[offset + 2] as i32;
            luma[y * ys as usize + x] = ((66 * r + 129 * g + 25 * b + 128) / 256 + 16) as u8;
            if y % 2 == 0 && x % 2 == 0 {
                u[(y / 2) * us as usize + x / 2] =
                    ((-38 * r - 74 * g + 112 * b + 128).div_euclid(256) + 128) as u8;
                v[(y / 2) * vs as usize + x / 2] =
                    ((112 * r - 94 * g - 18 * b + 128).div_euclid(256) + 128) as u8;
            }
        }
    }
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_requires_a_live_grant_covering_every_track() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        for connection in [ConnectionState::Disconnected, ConnectionState::Reconnecting] {
            assert!(check_transport(connection, 101, now).is_err());
        }
        assert!(check_transport(ConnectionState::Connected, 100, now).is_err());
        assert!(check_transport(ConnectionState::Connected, 101, now).is_ok());

        let display = Source {
            id: "display:1".into(),
            kind: Kind::ScreenShare,
        };
        let camera = Source {
            id: "camera:1".into(),
            kind: Kind::Camera,
        };
        let sources = [&display, &camera];
        assert!(covers_sources(
            &["screen_share".into(), "camera".into()],
            &sources
        ));
        assert!(!covers_sources(&["screen_share".into()], &sources));
        assert!(!covers_sources(&[], &sources));
    }

    #[test]
    fn pressure_reduces_live_rate_before_size_and_recovers_in_steps() {
        for (device, quality) in [
            (true, ConnectionQuality::Excellent),
            (false, ConnectionQuality::Poor),
            (false, ConnectionQuality::Lost),
        ] {
            let mut video = LiveVideo::default();
            for _ in 0..20 {
                video.observe(device, quality);
                video.observe(false, ConnectionQuality::Good);
            }
            assert_eq!(video.profile(), (Duration::from_millis(125), 640));
            for (ms, edge) in [(250, 640), (375, 480), (500, 320), (500, 320)] {
                for _ in 0..3 {
                    video.observe(device, quality);
                }
                assert_eq!(video.profile(), (Duration::from_millis(ms), edge));
            }
            for level in (0..3).rev() {
                for _ in 0..9 {
                    video.observe(false, ConnectionQuality::Good);
                }
                assert_eq!(video.level, level + 1);
                video.observe(false, ConnectionQuality::Excellent);
                assert_eq!(video.level, level);
            }
        }
    }

    #[test]
    fn disabling_live_sharing_requires_a_confirmed_clear_server_request() {
        let mut state = RecordingState {
            enabled: true,
            finished: false,
            generation: 0,
            live_video: LiveVideo::default(),
            status: waiting(true),
            sources: Vec::new(),
            buffers: HashMap::from([("display:1".into(), Buffer::new(Kind::ScreenShare))]),
        };
        for required in [Some(true), None] {
            state.status.required = required;
            assert!(state.set_enabled("current".into(), false).is_err());
            assert!(state.enabled);
            assert_eq!(state.generation, 0);
            assert!(state.buffers.contains_key("display:1"));
        }

        state.status.required = Some(false);
        state.status.session_required = true;
        assert!(state.set_enabled("current".into(), false).is_err());
        assert!(state.enabled);
        state.status.session_required = false;

        state.status.required = Some(false);
        let status = state.set_enabled("current".into(), false).unwrap();
        assert!(!state.enabled);
        assert_eq!(status.state, "disabled");
        assert_eq!(state.generation, 1);
        assert!(state.buffers.is_empty());
    }

    #[test]
    fn recording_feed_is_scoped_to_the_activated_tracks_and_recording() {
        let sources = [
            Source {
                id: "display:1".into(),
                kind: Kind::ScreenShare,
            },
            Source {
                id: "camera:1".into(),
                kind: Kind::Camera,
            },
            Source {
                id: "camera:2".into(),
                kind: Kind::Camera,
            },
            Source {
                id: "mic:1".into(),
                kind: Kind::Microphone,
            },
            Source {
                id: "mic:2".into(),
                kind: Kind::Microphone,
            },
        ];
        let session = Uuid::new_v4();
        let recording = Arc::new(Recording {
            session,
            policy: crate::live_policy::RecordingPolicy {
                session_id: session,
                device_policy: Default::default(),
                version: 1,
                required: false,
                can_publish: true,
                allowed_sources: vec![Kind::ScreenShare, Kind::Camera, Kind::Microphone],
            },
            id: "current".into(),
            demand_check: tokio::sync::Mutex::new(()),
            state: Mutex::new(RecordingState {
                enabled: true,
                finished: false,
                generation: 0,
                live_video: LiveVideo::default(),
                status: waiting(true),
                sources: sources.to_vec(),
                buffers: HashMap::new(),
            }),
        });
        let live = ReviewerLive {
            active: Arc::new(Mutex::new(Some(recording.clone()))),
            ..ReviewerLive::default()
        };
        let view = |pixels: &'static [u8]| VideoView {
            width: 1,
            height: 1,
            stride: 4,
            format: "BGRA",
            pixels,
        };
        live.video("current", "camera:1", view(&[1, 2, 3, 255]));
        assert!(recording.state.lock().unwrap().buffers.is_empty());
        recording.state.lock().unwrap().buffers = sources
            .iter()
            .map(|source| (source.id.clone(), Buffer::new(source.kind)))
            .collect();
        live.video("previous", "display:1", view(&[1, 2, 3, 255]));
        live.video("current", "camera:1", view(&[1, 2, 3, 255]));
        live.video("current", "camera:2", view(&[4, 5, 6, 255]));
        for (id, amplitude) in [("mic:1", 100_i16), ("mic:2", -200_i16)] {
            let pcm = amplitude.to_le_bytes().repeat(480);
            live.audio(
                "current",
                id,
                0,
                48_000,
                1,
                16,
                PcmSampleFormat::Integer,
                2,
                &pcm,
            );
        }
        {
            let state = recording.state.lock().unwrap();
            assert!(matches!(
                state.buffers["display:1"],
                Buffer::Video { latest: None, .. }
            ));
            for (id, rgb) in [("camera:1", [3, 2, 1]), ("camera:2", [6, 5, 4])] {
                assert!(
                    matches!(&state.buffers[id], Buffer::Video { latest: Some(frame), .. } if frame.rgb == rgb)
                );
            }
            for (id, level) in [("mic:1", 100), ("mic:2", -200)] {
                assert!(matches!(&state.buffers[id], Buffer::Audio { frames, .. }
                    if frames.len() == 1 && frames[0].samples[0] == level));
            }
        }
        // Losing a live lease discards only ephemeral samples. A delayed
        // cleanup from another publication cannot clear the current buffers.
        recording.clear_publication(1);
        assert_eq!(recording.state.lock().unwrap().buffers.len(), sources.len());
        recording.clear_publication(0);
        assert!(recording.state.lock().unwrap().buffers.is_empty());
        assert!(recording.allowed(0));
        assert_eq!(recording.state.lock().unwrap().sources.len(), sources.len());
        live.stop_capture("previous");
        assert!(recording.allowed(0));
        live.stop_capture("current");
        assert!(!recording.allowed(0));
        assert!(recording.state.lock().unwrap().buffers.is_empty());
    }
}
