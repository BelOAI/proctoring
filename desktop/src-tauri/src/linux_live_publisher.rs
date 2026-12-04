//! Linux display and optional consented camera/microphone LiveKit publisher.
//!
//! This path consumes a separate, two-frame bounded tap of the existing
//! PipeWire capture. It never captures a camera or system audio and never blocks the
//! recording worker when the publisher is slow. It is enabled only while a
//! recording is active; closing the capture feed, reaching a lease/deadline,
//! or an explicit stop closes the room and releases the server lease.

use crate::{
    linux_capture::{
        self, LinuxCaptureState, LiveAudioChunk, LiveAudioReceiver, LiveCameraReceiver,
        LiveFrameReceiver,
    },
    live_publisher::{self, PublisherGrant},
};
use livekit::{
    options::TrackPublishOptions,
    prelude::{LocalTrack, LocalVideoTrack, Room, RoomOptions, TrackSource},
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
        video_frame::{I420Buffer, VideoFrame, VideoRotation},
        video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution},
    },
};
use proctoring_client_core::live_audio::{LiveAudioFrameAssembler, PcmSampleFormat};
use proctoring_contracts::LiveMediaSource;
use proctoring_linux_capture::{AudioRole, VideoFrame as PipeWireFrame};
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{command, State};
use tokio::runtime::Builder;
use uuid::Uuid;

pub(crate) const LIVE_FRAME_QUEUE_CAPACITY: usize = 2;
const TARGET_FPS: Duration = Duration::from_millis(100);
const RENEW_EVERY: Duration = Duration::from_secs(15);
const FRAME_WAIT_DEADLINE: Duration = Duration::from_secs(5);
const MAX_WIDTH: u32 = 1280;
const MAX_HEIGHT: u32 = 720;

#[derive(Default)]
pub struct LinuxLivePublisherState(
    Mutex<Option<PublisherTask>>,
    AtomicBool,
    AtomicU64,
    Mutex<Option<LinuxLivePublisherStatus>>,
);

struct StartReservation<'a> {
    active: &'a AtomicBool,
    session_id: Uuid,
    lease_id: Uuid,
    grant_obtained: bool,
    stop: Option<mpsc::Sender<()>>,
    committed: bool,
}

impl Drop for StartReservation<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.active.store(false, Ordering::Release);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if self.grant_obtained {
            let session_id = self.session_id;
            let lease_id = self.lease_id;
            let _ = thread::Builder::new()
                .name("proctoring-live-start-cleanup".into())
                .spawn(move || {
                    if let Ok(runtime) = Builder::new_current_thread().enable_all().build() {
                        let _ = runtime.block_on(live_publisher::release_publisher_lease(
                            session_id, lease_id,
                        ));
                    }
                });
        }
    }
}

struct PublisherTask {
    session_id: Uuid,
    stop: mpsc::Sender<()>,
    status: Arc<Mutex<LinuxLivePublisherStatus>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxLivePublisherStatus {
    pub state: &'static str,
    pub session_id: Option<String>,
    pub lease_id: Option<String>,
    pub room: Option<String>,
    pub expires_at: Option<i64>,
    pub transport: &'static str,
    pub source: &'static str,
    pub display_id: Option<String>,
    pub message: String,
    pub published_frames: u64,
    pub dropped_frames: u64,
    pub published_audio_frames: u64,
    pub dropped_audio_chunks: u64,
    pub published_system_audio_frames: u64,
    pub dropped_system_audio_chunks: u64,
    pub published_camera_frames: u64,
    pub dropped_camera_frames: u64,
}

impl LinuxLivePublisherStatus {
    fn idle() -> Self {
        Self {
            state: "idle",
            session_id: None,
            lease_id: None,
            room: None,
            expires_at: None,
            transport: "livekit-rust",
            source: "linux-display-only",
            display_id: None,
            message: "Live display is off. No camera or audio is published.".into(),
            published_frames: 0,
            dropped_frames: 0,
            published_audio_frames: 0,
            dropped_audio_chunks: 0,
            published_system_audio_frames: 0,
            dropped_system_audio_chunks: 0,
            published_camera_frames: 0,
            dropped_camera_frames: 0,
        }
    }
}

#[command]
pub fn linux_live_publisher_status(
    state: State<'_, LinuxLivePublisherState>,
) -> Result<LinuxLivePublisherStatus, String> {
    let guard = state
        .0
        .lock()
        .map_err(|_| "Linux live publisher state is unavailable.")?;
    match guard.as_ref() {
        Some(task) => task
            .status
            .lock()
            .map(|status| visible_status(&status))
            .map_err(|_| "Linux live publisher status is unavailable.".into()),
        None if state.1.load(Ordering::Acquire) => {
            let mut status = LinuxLivePublisherStatus::idle();
            status.state = "starting";
            status.message = "Acquiring an authorized display publisher lease.".into();
            Ok(status)
        }
        None => Ok(terminal_status(&state.3)),
    }
}

#[command]
pub async fn linux_live_publisher_start(
    state: State<'_, LinuxLivePublisherState>,
    capture: State<'_, LinuxCaptureState>,
    reviewer: State<'_, crate::reviewer_live::ReviewerLive>,
    session_id: String,
    recording_id: String,
    source_id: String,
    publish_microphone: Option<bool>,
    publish_camera: Option<bool>,
    publish_system_audio: Option<bool>,
) -> Result<LinuxLivePublisherStatus, String> {
    if reviewer.is_managed(&recording_id) {
        return Err("Use the current recording’s live viewing control.".into());
    }
    if terminal_status(&state.3).state == "release_unconfirmed" {
        return Err("Wait for the previous sharing lease to end before sharing again.".into());
    }
    let publish_microphone = publish_microphone.unwrap_or(false);
    let publish_camera = publish_camera.unwrap_or(false);
    let publish_system_audio = publish_system_audio.unwrap_or(false);
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let generation = state.2.load(Ordering::Acquire);
    {
        let mut task_state = state
            .0
            .lock()
            .map_err(|_| "Linux live publisher state is unavailable.")?;
        if task_state
            .as_ref()
            .and_then(|task| task.status.lock().ok())
            .is_some_and(|status| visible_status(&status).state == "release_unconfirmed")
        {
            return Err("Wait for the previous sharing lease to end before sharing again.".into());
        }
        let reaped = match reap_finished_task(&mut task_state) {
            Ok(reaped) => reaped,
            Err(error) => {
                state.1.store(false, Ordering::Release);
                return Err(error);
            }
        };
        if reaped {
            state.1.store(false, Ordering::Release);
        }
        if task_state.is_some() {
            return Err("A Linux live publisher is already active.".into());
        }
        state
            .1
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "A Linux live publisher is already starting or active.")?;
    }

    let lease_id = Uuid::new_v4();
    let mut reservation = StartReservation {
        active: &state.1,
        session_id,
        lease_id,
        grant_obtained: false,
        stop: None,
        committed: false,
    };
    let capabilities = crate::auth::fetch_session_capabilities(session_id).await?;
    if capabilities.session_id != session_id
        || !capabilities
            .live_media_policy
            .allowed_sources
            .contains(&LiveMediaSource::ScreenShare)
        || (publish_microphone
            && !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::Microphone))
        || (publish_camera
            && !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::Camera))
        || (publish_system_audio
            && !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::SystemAudio))
    {
        return Err(
            "The host policy does not allow the requested live-media sources for this session."
                .into(),
        );
    }
    if publish_microphone {
        live_publisher::record_microphone_consent(
            session_id,
            capabilities.live_media_policy.version,
        )
        .await?;
    } else {
        live_publisher::revoke_microphone_consent(session_id).await?;
    }
    if publish_camera {
        live_publisher::record_camera_consent(session_id, capabilities.live_media_policy.version)
            .await?;
    } else {
        live_publisher::revoke_camera_consent(session_id).await?;
    }
    if publish_system_audio {
        live_publisher::record_system_audio_consent(
            session_id,
            capabilities.live_media_policy.version,
        )
        .await?;
    } else {
        live_publisher::revoke_system_audio_consent(session_id).await?;
    }
    let grant = match live_publisher::request_publisher_grant(session_id, lease_id, false).await {
        Ok(grant) => grant,
        Err(error) => {
            state.1.store(false, Ordering::Release);
            return Err(error);
        }
    };
    reservation.grant_obtained = true;
    if !publisher_sources_match(
        &grant,
        publish_microphone,
        publish_camera,
        publish_system_audio,
    ) {
        return Err(
            "The publisher grant did not match the participant's live-media choice.".into(),
        );
    }
    if generation != state.2.load(Ordering::Acquire) {
        return Err("Live publisher start was canceled.".into());
    }
    // Acquire authorization before consuming the one-use receiver. A failed
    // viewer/entitlement check therefore does not disable a later retry.
    let frames = match linux_capture::take_live_frame_receiver(
        &capture,
        session_id,
        &recording_id,
        &source_id,
    ) {
        Ok(frames) => frames,
        Err(error) => return Err(error),
    };
    let audio = if publish_microphone {
        Some(linux_capture::take_live_audio_receiver(&capture, session_id, &recording_id, AudioRole::Microphone).map_err(|error| {
            format!("{error} The publisher lease is released best-effort; lease expiry is the fallback.")
        })?)
    } else {
        None
    };
    let system_audio = if publish_system_audio {
        Some(linux_capture::take_live_audio_receiver(&capture, session_id, &recording_id, AudioRole::SystemAudio).map_err(|error| {
            format!("{error} The publisher lease is released best-effort; lease expiry is the fallback.")
        })?)
    } else {
        None
    };
    let camera = if publish_camera {
        Some(linux_capture::take_live_camera_receiver(&capture, session_id, &recording_id).map_err(|error| {
            format!("{error} The publisher lease is released best-effort; lease expiry is the fallback.")
        })?)
    } else {
        None
    };
    let status = Arc::new(Mutex::new(LinuxLivePublisherStatus {
        state: "starting",
        session_id: Some(session_id.to_string()),
        lease_id: Some(lease_id.to_string()),
        room: Some(grant.room.clone()),
        expires_at: Some(grant.expires_at),
        transport: "livekit-rust",
        source: linux_source_label(publish_microphone, publish_camera, publish_system_audio),
        display_id: Some(source_id.clone()),
        message: if publish_microphone || publish_camera || publish_system_audio {
            "Connecting display and explicitly consented live-media tracks."
        } else {
            "Connecting a display-only track. Camera and audio are not published."
        }
        .into(),
        published_frames: 0,
        dropped_frames: 0,
        published_audio_frames: 0,
        dropped_audio_chunks: 0,
        published_system_audio_frames: 0,
        dropped_system_audio_chunks: 0,
        published_camera_frames: 0,
        dropped_camera_frames: 0,
    }));
    let (stop, stop_rx) = mpsc::channel();
    reservation.stop = Some(stop.clone());
    let worker_status = Arc::clone(&status);
    let worker = thread::Builder::new()
        .name("proctoring-linux-livekit".into())
        .spawn(move || {
            run_publisher(
                session_id,
                grant,
                frames,
                audio,
                system_audio,
                camera,
                publish_microphone,
                publish_camera,
                publish_system_audio,
                stop_rx,
                worker_status,
            );
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            return Err(format!(
                "Could not start Linux live publisher worker: {error}"
            ));
        }
    };
    let result = match status.lock() {
        Ok(status) => status.clone(),
        Err(_) => {
            let _ = stop.send(());
            let _ = worker.join();
            state.1.store(false, Ordering::Release);
            return Err("Linux live publisher status is unavailable.".into());
        }
    };
    let mut task_state = match state.0.lock() {
        Ok(task_state) => task_state,
        Err(_) => {
            let _ = stop.send(());
            let _ = worker.join();
            state.1.store(false, Ordering::Release);
            return Err("Linux live publisher state is unavailable.".into());
        }
    };
    if task_state.is_some() || generation != state.2.load(Ordering::Acquire) {
        let _ = stop.send(());
        let _ = worker.join();
        return Err("Live publisher start was canceled or another publisher became active.".into());
    }
    *task_state = Some(PublisherTask {
        session_id,
        stop,
        status,
        worker: Some(worker),
    });
    reservation.committed = true;
    Ok(result)
}

#[command]
pub async fn linux_live_publisher_stop(
    state: State<'_, LinuxLivePublisherState>,
) -> Result<LinuxLivePublisherStatus, String> {
    state.2.fetch_add(1, Ordering::AcqRel);
    let task = {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "Linux live publisher state is unavailable.")?;
        guard.take()
    };
    let Some(mut task) = task else {
        return Ok(terminal_status(&state.3));
    };
    if let Ok(mut status) = task.status.lock() {
        if matches!(status.state, "starting" | "publishing") {
            status.state = "stopping";
        }
    }
    let _ = task.stop.send(());
    let join_result = if let Some(worker) = task.worker.take() {
        match tokio::task::spawn_blocking(move || worker.join()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("Linux live publisher worker panicked.".to_owned()),
            Err(_) => Err("Linux live publisher stop worker failed.".to_owned()),
        }
    } else {
        Ok(())
    };
    // Worker attempts release on every exit. If it could not confirm release,
    // leave a retry path through the ordinary release command/status surface.
    let _ = task.session_id;
    state.1.store(false, Ordering::Release);
    join_result.and_then(|()| remember_terminal(&state.3, &task.status))
}

fn reap_finished_task(guard: &mut Option<PublisherTask>) -> Result<bool, String> {
    if guard
        .as_ref()
        .is_some_and(|task| task.worker.as_ref().is_some_and(JoinHandle::is_finished))
    {
        if let Some(mut task) = guard.take() {
            if let Some(worker) = task.worker.take() {
                worker
                    .join()
                    .map_err(|_| "Linux live publisher worker panicked.")?;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn run_publisher(
    session_id: Uuid,
    mut grant: PublisherGrant,
    frames: LiveFrameReceiver,
    audio: Option<LiveAudioReceiver>,
    system_audio: Option<LiveAudioReceiver>,
    camera: Option<LiveCameraReceiver>,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
    stop: mpsc::Receiver<()>,
    status: Arc<Mutex<LinuxLivePublisherStatus>>,
) {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            set_failed(&status, "Could not initialize the native LiveKit runtime.");
            release_best_effort(session_id, grant.lease_id, &status);
            return;
        }
    };
    let deadline = Instant::now() + FRAME_WAIT_DEADLINE;
    let first_frame = loop {
        if stop_requested(&stop) {
            release_best_effort(session_id, grant.lease_id, &status);
            set_stopped(&status);
            return;
        }
        match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => break frame,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                release_best_effort(session_id, grant.lease_id, &status);
                set_stopped(&status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                set_failed(
                    &status,
                    "No bounded Linux display frame arrived before startup deadline.",
                );
                release_best_effort(session_id, grant.lease_id, &status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    if !is_bgra(&first_frame.pixel_format) || first_frame.width == 0 || first_frame.height == 0 {
        set_failed(
            &status,
            "The Linux display backend returned an unsupported frame format.",
        );
        release_best_effort(session_id, grant.lease_id, &status);
        return;
    }
    let first_camera_frame = if let Some(receiver) = camera.as_ref() {
        let camera_deadline = Instant::now() + FRAME_WAIT_DEADLINE;
        loop {
            if stop_requested(&stop) {
                release_best_effort(session_id, grant.lease_id, &status);
                set_stopped(&status);
                return;
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(frame) if valid_camera_frame(&frame) => break Some(frame),
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    set_failed(
                        &status,
                        "The bounded Linux camera live tap disconnected during startup.",
                    );
                    release_best_effort(session_id, grant.lease_id, &status);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= camera_deadline => {
                    set_failed(
                        &status,
                        "No portal-authorized Linux camera frame arrived before startup deadline.",
                    );
                    release_best_effort(session_id, grant.lease_id, &status);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    } else {
        None
    };
    let camera_resolution = first_camera_frame
        .as_ref()
        .map(|frame| bounded_resolution(frame.width, frame.height));
    let resolution = bounded_resolution(first_frame.width, first_frame.height);
    let display_source_id = first_frame.source_id.clone();
    let mut connected = match runtime.block_on(connect_room(
        &grant,
        &resolution,
        &display_source_id,
        publish_microphone,
        publish_camera,
        publish_system_audio,
        camera_resolution.as_ref(),
    )) {
        Ok(connected) => connected,
        Err(_) => {
            set_failed(
                &status,
                "Could not connect the authorized Linux LiveKit publisher.",
            );
            release_best_effort(session_id, grant.lease_id, &status);
            return;
        }
    };
    let mut last_sent = Instant::now() - TARGET_FPS;
    let mut next_renewal = Instant::now() + RENEW_EVERY;
    let mut published = 0_u64;
    let mut dropped = first_frame.dropped_before;
    let mut published_audio = 0_u64;
    let mut dropped_audio = 0_u64;
    let mut published_system_audio = 0_u64;
    let mut dropped_system_audio = 0_u64;
    let mut published_camera = 0_u64;
    let mut dropped_camera = first_camera_frame
        .as_ref()
        .map_or(0, |frame| frame.dropped_before);
    let mut audio_assembler = LiveAudioFrameAssembler::default();
    let mut system_audio_assembler = LiveAudioFrameAssembler::default();
    let mut pending = Some(first_frame);
    let mut pending_camera = first_camera_frame;
    let mut last_camera_sent = Instant::now() - TARGET_FPS;
    'publisher: loop {
        if stop_requested(&stop) {
            break;
        }
        if !frames.is_active()
            || camera
                .as_ref()
                .is_some_and(|receiver| !receiver.is_active())
            || system_audio
                .as_ref()
                .is_some_and(|receiver| !receiver.is_active())
            || audio.as_ref().is_some_and(|receiver| !receiver.is_active())
        {
            set_stopped(&status);
            break;
        }
        let now_unix = unix_time();
        if now_unix.is_none_or(|now| now >= grant.expires_at || now >= grant.token_expires_at) {
            set_failed(&status, "The live publisher grant reached its deadline.");
            break;
        }
        if Instant::now() >= next_renewal {
            match runtime.block_on(live_publisher::request_publisher_grant(
                session_id,
                grant.lease_id,
                true,
            )) {
                Ok(next_grant) => {
                    if !publisher_sources_match(
                        &next_grant,
                        publish_microphone,
                        publish_camera,
                        publish_system_audio,
                    ) {
                        set_failed(&status, "The renewed live publisher grant no longer matches participant consent.");
                        break;
                    }
                    let _ = runtime.block_on(connected.0.close());
                    grant = next_grant;
                    match runtime.block_on(connect_room(
                        &grant,
                        &resolution,
                        &display_source_id,
                        publish_microphone,
                        publish_camera,
                        publish_system_audio,
                        camera_resolution.as_ref(),
                    )) {
                        Ok(next_connected) => connected = next_connected,
                        Err(_) => {
                            set_failed(
                                &status,
                                "LiveKit reconnect failed while renewing the publisher grant.",
                            );
                            break;
                        }
                    }
                    next_renewal = Instant::now() + RENEW_EVERY;
                }
                Err(_) => {
                    set_failed(
                        &status,
                        "No active authorized viewers remain, or the live publisher grant was revoked.",
                    );
                    break;
                }
            }
        }
        if let Some(receiver) = audio.as_ref() {
            if !receiver.is_active() {
                set_failed(&status, "The active recording microphone tap stopped.");
                break 'publisher;
            }
            dropped_audio = dropped_audio.saturating_add(receiver.take_dropped());
            for _ in 0..10 {
                match receiver.try_recv() {
                    Ok(chunk) => {
                        let Some(source) = connected.3.as_ref() else {
                            dropped_audio = dropped_audio.saturating_add(1);
                            continue;
                        };
                        let frames = match microphone_frames(&mut audio_assembler, &chunk) {
                            Ok(frames) => frames,
                            Err(()) => {
                                dropped_audio = dropped_audio.saturating_add(1);
                                continue;
                            }
                        };
                        for frame in frames {
                            let audio_frame = AudioFrame {
                                data: frame.samples.to_vec().into(),
                                sample_rate: 48_000,
                                num_channels: 1,
                                samples_per_channel: 480,
                            };
                            if runtime.block_on(source.capture_frame(&audio_frame)).is_ok() {
                                published_audio = published_audio.saturating_add(1);
                            } else {
                                dropped_audio = dropped_audio.saturating_add(1);
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        set_failed(
                            &status,
                            "The bounded Linux microphone live tap disconnected.",
                        );
                        break 'publisher;
                    }
                }
            }
        }
        if let Some(receiver) = system_audio.as_ref() {
            if !receiver.is_active() {
                set_failed(&status, "The active recording system-audio tap stopped.");
                break 'publisher;
            }
            dropped_system_audio = dropped_system_audio.saturating_add(receiver.take_dropped());
            for _ in 0..10 {
                match receiver.try_recv() {
                    Ok(chunk) => {
                        let Some(source) = connected.5.as_ref() else {
                            dropped_system_audio = dropped_system_audio.saturating_add(1);
                            continue;
                        };
                        let frames = match microphone_frames(&mut system_audio_assembler, &chunk) {
                            Ok(frames) => frames,
                            Err(()) => {
                                dropped_system_audio = dropped_system_audio.saturating_add(1);
                                continue;
                            }
                        };
                        for frame in frames {
                            let audio_frame = AudioFrame {
                                data: frame.samples.to_vec().into(),
                                sample_rate: 48_000,
                                num_channels: 1,
                                samples_per_channel: 480,
                            };
                            if runtime.block_on(source.capture_frame(&audio_frame)).is_ok() {
                                published_system_audio = published_system_audio.saturating_add(1);
                            } else {
                                dropped_system_audio = dropped_system_audio.saturating_add(1);
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        set_failed(&status, "The bounded Linux system-audio tap disconnected.");
                        break 'publisher;
                    }
                }
            }
        }
        if let Some(receiver) = camera.as_ref() {
            dropped_camera = dropped_camera.saturating_add(receiver.take_dropped());
            let next_camera = match pending_camera.take() {
                Some(frame) => Some(frame),
                None => match receiver.recv_timeout(Duration::ZERO) {
                    Ok(frame) => Some(frame),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        set_failed(&status, "The bounded Linux camera live tap disconnected.");
                        break 'publisher;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                },
            };
            if let Some(frame) = next_camera {
                dropped_camera = dropped_camera.saturating_add(frame.dropped_before);
                if valid_camera_frame(&frame) && last_camera_sent.elapsed() >= TARGET_FPS {
                    if let (Some(source), Some(camera_resolution)) =
                        (connected.4.as_ref(), camera_resolution.as_ref())
                    {
                        if let Some(buffer) = bgra_to_i420(&frame, camera_resolution) {
                            let mut live_frame =
                                VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                            live_frame.timestamp_us =
                                (frame.timestamp_ns / 1_000).min(i64::MAX as u64) as i64;
                            if source.capture_frame(&live_frame) {
                                published_camera = published_camera.saturating_add(1);
                                last_camera_sent = Instant::now();
                            } else {
                                dropped_camera = dropped_camera.saturating_add(1);
                            }
                        } else {
                            dropped_camera = dropped_camera.saturating_add(1);
                        }
                    } else {
                        dropped_camera = dropped_camera.saturating_add(1);
                    }
                } else {
                    dropped_camera = dropped_camera.saturating_add(1);
                }
            }
        }
        let frame = match pending.take() {
            Some(frame) => Some(frame),
            None => match frames.recv_timeout(Duration::from_millis(40)) {
                Ok(frame) => Some(frame),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            },
        };
        if let Some(frame) = frame {
            if !frames.is_active() {
                set_stopped(&status);
                break;
            }
            dropped = dropped.saturating_add(frame.dropped_before);
            if frame.source_id != connected.2 || !is_bgra(&frame.pixel_format) {
                dropped = dropped.saturating_add(1);
                continue;
            }
            if last_sent.elapsed() < TARGET_FPS {
                dropped = dropped.saturating_add(1);
                continue;
            }
            match bgra_to_i420(&frame, &resolution) {
                Some(buffer) => {
                    let mut live_frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                    live_frame.timestamp_us =
                        (frame.timestamp_ns / 1_000).min(i64::MAX as u64) as i64;
                    if connected.1.capture_frame(&live_frame) {
                        published = published.saturating_add(1);
                        last_sent = Instant::now();
                    } else {
                        dropped = dropped.saturating_add(1);
                    }
                }
                None => dropped = dropped.saturating_add(1),
            }
            if let Ok(mut current) = status.lock() {
                current.state = "publishing";
                current.published_frames = published;
                current.dropped_frames = dropped;
                current.published_audio_frames = published_audio;
                current.dropped_audio_chunks = dropped_audio;
                current.published_system_audio_frames = published_system_audio;
                current.dropped_system_audio_chunks = dropped_system_audio;
                current.published_camera_frames = published_camera;
                current.dropped_camera_frames = dropped_camera;
                current.message = format!(
                    "Publishing Linux display{}{}{}.",
                    if publish_microphone {
                        " and consented microphone audio"
                    } else {
                        ""
                    },
                    if publish_camera {
                        " and consented camera video"
                    } else {
                        ""
                    },
                    if publish_system_audio {
                        " and consented system audio"
                    } else {
                        ""
                    },
                );
            }
        }
    }
    let _ = runtime.block_on(connected.0.close());
    release_best_effort(session_id, grant.lease_id, &status);
    set_stopped(&status);
}

type ConnectedRoom = (
    Room,
    NativeVideoSource,
    String,
    Option<NativeAudioSource>,
    Option<NativeVideoSource>,
    Option<NativeAudioSource>,
);

async fn connect_room(
    grant: &PublisherGrant,
    resolution: &VideoResolution,
    display_source_id: &str,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
    camera_resolution: Option<&VideoResolution>,
) -> Result<ConnectedRoom, ()> {
    if publish_camera != camera_resolution.is_some()
        || !publisher_source_list_matches(
            &grant.publish_sources,
            publish_microphone,
            publish_camera,
            publish_system_audio,
        )
    {
        return Err(());
    }
    let (room, events) = Room::connect(
        &grant.livekit_url,
        grant.token.as_str(),
        RoomOptions::default(),
    )
    .await
    .map_err(|_| ())?;
    drop(events);
    let source = NativeVideoSource::new(resolution.clone(), true);
    let track = LocalVideoTrack::create_video_track(
        "proctoring-display",
        RtcVideoSource::Native(source.clone()),
    );
    room.local_participant()
        .publish_track(
            LocalTrack::Video(track),
            TrackPublishOptions {
                source: live_track_source(),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| ())?;
    let microphone = if publish_microphone {
        if !grant
            .publish_sources
            .iter()
            .any(|source| source == "microphone")
        {
            return Err(());
        }
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0);
        let track = livekit::prelude::LocalAudioTrack::create_audio_track(
            "proctoring-microphone",
            RtcAudioSource::Native(source.clone()),
        );
        room.local_participant()
            .publish_track(
                LocalTrack::Audio(track),
                TrackPublishOptions {
                    source: TrackSource::Microphone,
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ())?;
        Some(source)
    } else {
        None
    };
    let camera = if let Some(resolution) = camera_resolution {
        let source = NativeVideoSource::new(resolution.clone(), true);
        let track = LocalVideoTrack::create_video_track(
            "proctoring-camera",
            RtcVideoSource::Native(source.clone()),
        );
        room.local_participant()
            .publish_track(
                LocalTrack::Video(track),
                TrackPublishOptions {
                    source: TrackSource::Camera,
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ())?;
        Some(source)
    } else {
        None
    };
    let system_audio = if publish_system_audio {
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0);
        let track = livekit::prelude::LocalAudioTrack::create_audio_track(
            "proctoring-system-audio",
            RtcAudioSource::Native(source.clone()),
        );
        room.local_participant()
            .publish_track(
                LocalTrack::Audio(track),
                TrackPublishOptions {
                    source: live_system_audio_track_source(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ())?;
        Some(source)
    } else {
        None
    };
    Ok((
        room,
        source,
        display_source_id.to_owned(),
        microphone,
        camera,
        system_audio,
    ))
}

fn publisher_sources_match(
    grant: &PublisherGrant,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> bool {
    publisher_source_list_matches(
        &grant.publish_sources,
        publish_microphone,
        publish_camera,
        publish_system_audio,
    )
}

fn publisher_source_list_matches(
    publish_sources: &[String],
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> bool {
    let mut actual = publish_sources.to_vec();
    actual.sort_unstable();
    let mut expected = vec!["screen_share".to_owned()];
    if publish_microphone {
        expected.push("microphone".to_owned());
    }
    if publish_camera {
        expected.push("camera".to_owned());
    }
    if publish_system_audio {
        expected.push("screen_share_audio".to_owned());
    }
    expected.sort_unstable();
    actual == expected
}

fn valid_camera_frame(frame: &PipeWireFrame) -> bool {
    frame.source_id.starts_with("camera:")
        && is_bgra(&frame.pixel_format)
        && frame.width > 0
        && frame.height > 0
        && frame.width <= 8192
        && frame.height <= 8192
        && usize::try_from(frame.row_stride)
            .ok()
            .is_some_and(|stride| stride >= frame.width as usize * 4)
        && usize::try_from(frame.row_stride)
            .ok()
            .and_then(|stride| stride.checked_mul(frame.height as usize))
            .is_some_and(|required| required <= 64 * 1024 * 1024 && frame.pixels.len() >= required)
}

fn microphone_frames(
    assembler: &mut LiveAudioFrameAssembler,
    chunk: &LiveAudioChunk,
) -> Result<Vec<proctoring_client_core::live_audio::TimedMonoFrame>, ()> {
    let mut bytes = Vec::with_capacity(chunk.samples_f32.len().saturating_mul(4));
    for sample in &chunk.samples_f32 {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    assembler
        .push(
            chunk.timestamp_ns,
            chunk.sample_rate,
            chunk.channels,
            32,
            PcmSampleFormat::Float,
            u32::from(chunk.channels).saturating_mul(4),
            &bytes,
        )
        .map_err(|_| ())
}

fn bounded_resolution(width: u32, height: u32) -> VideoResolution {
    let scale = (MAX_WIDTH as f64 / width as f64)
        .min(MAX_HEIGHT as f64 / height as f64)
        .min(1.0);
    let even = |value: f64| ((value.floor() as u32).max(2)) & !1;
    VideoResolution {
        width: even(width as f64 * scale),
        height: even(height as f64 * scale),
    }
}

fn live_track_source() -> TrackSource {
    TrackSource::Screenshare
}

fn live_system_audio_track_source() -> TrackSource {
    TrackSource::ScreenshareAudio
}

fn linux_source_label(
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> &'static str {
    match (publish_microphone, publish_camera, publish_system_audio) {
        (false, false, false) => "linux-display-only",
        (true, false, false) => "linux-display-and-microphone",
        (false, true, false) => "linux-display-and-camera",
        (true, true, false) => "linux-display-camera-and-microphone",
        (false, false, true) => "linux-display-and-system-audio",
        (true, false, true) => "linux-display-microphone-and-system-audio",
        (false, true, true) => "linux-display-camera-and-system-audio",
        (true, true, true) => "linux-display-camera-microphone-and-system-audio",
    }
}

fn bgra_to_i420(frame: &PipeWireFrame, resolution: &VideoResolution) -> Option<I420Buffer> {
    let source_width = usize::try_from(frame.width).ok()?;
    let source_height = usize::try_from(frame.height).ok()?;
    let stride = usize::try_from(frame.row_stride).ok()?;
    let target_width = usize::try_from(resolution.width).ok()?;
    let target_height = usize::try_from(resolution.height).ok()?;
    if source_width > 8192
        || source_height > 8192
        || stride < source_width.checked_mul(4)?
        || frame.pixels.len() < stride.checked_mul(source_height)?
        || target_width % 2 != 0
        || target_height % 2 != 0
    {
        return None;
    }
    let mut output = I420Buffer::new_black(resolution.width, resolution.height);
    let (stride_y, stride_u, stride_v) = output.strides();
    let (y_plane, u_plane, v_plane) = output.data_mut();
    for y in 0..target_height {
        let source_y = y * source_height / target_height;
        for x in 0..target_width {
            let source_x = x * source_width / target_width;
            let offset = source_y
                .checked_mul(stride)?
                .checked_add(source_x.checked_mul(4)?)?;
            let b = frame.pixels[offset] as f32;
            let g = frame.pixels[offset + 1] as f32;
            let r = frame.pixels[offset + 2] as f32;
            y_plane[y * stride_y as usize + x] =
                (0.257 * r + 0.504 * g + 0.098 * b + 16.0).clamp(0.0, 255.0) as u8;
        }
    }
    for y in (0..target_height).step_by(2) {
        let source_y = y * source_height / target_height;
        for x in (0..target_width).step_by(2) {
            let source_x = x * source_width / target_width;
            let offset = source_y
                .checked_mul(stride)?
                .checked_add(source_x.checked_mul(4)?)?;
            let b = frame.pixels[offset] as f32;
            let g = frame.pixels[offset + 1] as f32;
            let r = frame.pixels[offset + 2] as f32;
            let u = (-0.148 * r - 0.291 * g + 0.439 * b + 128.0).clamp(0.0, 255.0) as u8;
            let v = (0.439 * r - 0.368 * g - 0.071 * b + 128.0).clamp(0.0, 255.0) as u8;
            let chroma = (y / 2) * stride_u as usize + x / 2;
            u_plane[chroma] = u;
            v_plane[(y / 2) * stride_v as usize + x / 2] = v;
        }
    }
    Some(output)
}

fn unix_time() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs() as i64)
}

fn stop_requested(stop: &mpsc::Receiver<()>) -> bool {
    matches!(
        stop.try_recv(),
        Ok(()) | Err(mpsc::TryRecvError::Disconnected)
    )
}

fn is_bgra(pixel_format: &str) -> bool {
    matches!(pixel_format, "Bgra" | "BGRA")
}

fn release_best_effort(session_id: Uuid, lease_id: Uuid, status: &Mutex<LinuxLivePublisherStatus>) {
    let released = Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .is_some_and(|runtime| {
            runtime
                .block_on(live_publisher::release_publisher_lease(
                    session_id, lease_id,
                ))
                .is_ok()
        });
    if !released {
        if let Ok(mut current) = status.lock() {
            current.state = "release_unconfirmed";
            current.message =
                "Live media stopped. Server release is pending until the sharing lease expires."
                    .into();
        }
    }
}

fn visible_status(status: &LinuxLivePublisherStatus) -> LinuxLivePublisherStatus {
    if status.state == "release_unconfirmed"
        && status
            .expires_at
            .is_some_and(|end| end <= crate::unix_time().unwrap_or_default())
    {
        LinuxLivePublisherStatus::idle()
    } else {
        status.clone()
    }
}

fn terminal_status(terminal: &Mutex<Option<LinuxLivePublisherStatus>>) -> LinuxLivePublisherStatus {
    terminal
        .lock()
        .ok()
        .and_then(|stored| stored.as_ref().map(visible_status))
        .unwrap_or_else(LinuxLivePublisherStatus::idle)
}

fn remember_terminal(
    terminal: &Mutex<Option<LinuxLivePublisherStatus>>,
    task: &Mutex<LinuxLivePublisherStatus>,
) -> Result<LinuxLivePublisherStatus, String> {
    let status = task.lock().map_err(|_| "Sharing status is unavailable.")?;
    let next = if status.state == "release_unconfirmed" {
        visible_status(&status)
    } else {
        LinuxLivePublisherStatus::idle()
    };
    *terminal
        .lock()
        .map_err(|_| "Sharing status is unavailable.")? =
        (next.state != "idle").then(|| next.clone());
    Ok(next)
}

fn set_failed(status: &Arc<Mutex<LinuxLivePublisherStatus>>, message: &str) {
    if let Ok(mut current) = status.lock() {
        current.state = "failed";
        current.message = message.into();
    }
}

fn set_stopped(status: &Arc<Mutex<LinuxLivePublisherStatus>>) {
    if let Ok(mut current) = status.lock() {
        if !matches!(current.state, "failed" | "release_unconfirmed") {
            current.state = "idle";
            current.message = "Live publisher stopped; all published tracks were closed.".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        live_system_audio_track_source, live_track_source, publisher_source_list_matches,
        LinuxLivePublisherStatus, TrackSource,
    };

    fn sources(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn idle_status_discloses_display_only_live_scope() {
        let status = LinuxLivePublisherStatus::idle();

        assert_eq!(status.state, "idle");
        assert_eq!(status.source, "linux-display-only");
        assert!(status.message.contains("No camera or audio is published"));
        assert_eq!(status.published_frames, 0);
        assert_eq!(status.dropped_frames, 0);
    }

    #[test]
    fn published_track_is_classified_as_screen_share() {
        assert!(matches!(live_track_source(), TrackSource::Screenshare));
        assert!(matches!(
            live_system_audio_track_source(),
            TrackSource::ScreenshareAudio
        ));
    }

    #[test]
    fn grant_must_match_exactly_the_consented_sources() {
        assert!(publisher_source_list_matches(
            &sources(&["screen_share"]),
            false,
            false,
            false
        ));
        assert!(publisher_source_list_matches(
            &sources(&["screen_share", "microphone"]),
            true,
            false,
            false
        ));
        assert!(!publisher_source_list_matches(
            &sources(&["screen_share", "microphone"]),
            false,
            false,
            false
        ));
        assert!(!publisher_source_list_matches(
            &sources(&["screen_share", "camera"]),
            false,
            false,
            false
        ));
        assert!(!publisher_source_list_matches(
            &sources(&["screen_share", "screen_share_audio"]),
            false,
            false,
            false
        ));
        assert!(publisher_source_list_matches(
            &sources(&["camera", "screen_share"]),
            false,
            true,
            false
        ));
        assert!(publisher_source_list_matches(
            &sources(&["camera", "microphone", "screen_share"]),
            true,
            true,
            false
        ));
        assert!(!publisher_source_list_matches(
            &sources(&["camera", "screen_share"]),
            false,
            false,
            false
        ));
        assert!(publisher_source_list_matches(
            &sources(&["screen_share", "screen_share_audio"]),
            false,
            false,
            true
        ));
        assert!(publisher_source_list_matches(
            &sources(&["screen_share", "microphone", "camera", "screen_share_audio"]),
            true,
            true,
            true
        ));
        assert!(!publisher_source_list_matches(
            &sources(&["screen_share", "screen_share_audio"]),
            false,
            false,
            false
        ));
    }
}
