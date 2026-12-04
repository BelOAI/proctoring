//! Windows Graphics Capture display-only LiveKit publisher.
//!
//! Frames arrive over a separate two-frame tap from the active WGC recording
//! runtime. The live publisher never consumes or blocks the durable recording
//! queue, and raw pixels never cross Tauri IPC.

use crate::{
    live_publisher::{self, PublisherGrant},
    windows_capture::{self, WindowsCaptureState},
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
use proctoring_windows_capture::{LiveAudioChunk, LiveAudioReceiver, LiveAudioSource};
use proctoring_windows_capture::{LiveDisplayFrame, LiveFrameReceiver};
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

const TARGET_FPS: Duration = Duration::from_millis(100);
const RENEW_EVERY: Duration = Duration::from_secs(15);
const FRAME_WAIT_DEADLINE: Duration = Duration::from_secs(5);
const MAX_WIDTH: u32 = 1280;
const MAX_HEIGHT: u32 = 720;

#[derive(Default)]
pub struct WindowsLivePublisherState(
    Mutex<Option<PublisherTask>>,
    AtomicBool,
    AtomicU64,
    tokio::sync::Mutex<()>,
    Arc<Mutex<Option<WindowsLivePublisherStatus>>>,
    Arc<AtomicU64>,
);

struct PublisherTask {
    session_id: Uuid,
    stop: mpsc::Sender<()>,
    status: Arc<Mutex<WindowsLivePublisherStatus>>,
    worker: Option<JoinHandle<()>>,
}

struct StartReservation<'a> {
    active: &'a AtomicBool,
    session_id: Uuid,
    lease_id: Uuid,
    grant_obtained: bool,
    stop: Option<mpsc::Sender<()>>,
    terminal: Arc<Mutex<Option<WindowsLivePublisherStatus>>>,
    terminal_generation: Arc<AtomicU64>,
    generation: u64,
    status: Arc<Mutex<WindowsLivePublisherStatus>>,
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
            let terminal = Arc::clone(&self.terminal);
            let status = Arc::clone(&self.status);
            let terminal_generation = Arc::clone(&self.terminal_generation);
            let worker_generation = Arc::clone(&terminal_generation);
            let generation = self.generation;
            let cleanup = thread::Builder::new()
                .name("proctoring-windows-live-cleanup".into())
                .spawn(move || {
                    let confirmed = release_best_effort(session_id, lease_id);
                    if let Ok(mut current) = status.lock() {
                        current.state = if confirmed { "idle" } else { "release_unconfirmed" };
                        current.lease_release = if confirmed { "confirmed" } else { "expiry_fallback" };
                        current.message = if confirmed {
                            "Canceled publisher start; the lease was released.".into()
                        } else {
                            "Canceled publisher start; server release was not confirmed and lease expiry is the fallback.".into()
                        };
                        if worker_generation.load(Ordering::Acquire) == generation {
                            if let Ok(mut cached) = terminal.lock() {
                                *cached = Some(current.clone());
                            }
                        }
                    }
                });
            if cleanup.is_err() {
                if let Ok(mut current) = self.status.lock() {
                    current.state = "release_unconfirmed";
                    current.lease_release = "expiry_fallback";
                    current.message = "Canceled publisher start; lease cleanup could not start and lease expiry is the fallback.".into();
                    if terminal_generation.load(Ordering::Acquire) == generation {
                        if let Ok(mut cached) = self.terminal.lock() {
                            *cached = Some(current.clone());
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsLivePublisherStatus {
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
    pub lease_release: &'static str,
}

impl WindowsLivePublisherStatus {
    fn idle() -> Self {
        Self {
            state: "idle",
            session_id: None,
            lease_id: None,
            room: None,
            expires_at: None,
            transport: "livekit-rust",
            source: "windows-graphics-capture-display-only",
            display_id: None,
            message: "Live display is off. Camera and audio are not published.".into(),
            published_frames: 0,
            dropped_frames: 0,
            published_audio_frames: 0,
            dropped_audio_chunks: 0,
            published_system_audio_frames: 0,
            dropped_system_audio_chunks: 0,
            published_camera_frames: 0,
            dropped_camera_frames: 0,
            lease_release: "not_active",
        }
    }
}

#[command]
pub fn windows_live_publisher_status(
    state: State<'_, WindowsLivePublisherState>,
) -> Result<WindowsLivePublisherStatus, String> {
    let guard = state
        .0
        .lock()
        .map_err(|_| "Windows live publisher state is unavailable.")?;
    match guard.as_ref() {
        Some(task) => task
            .status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| "Windows live publisher status is unavailable.".into()),
        None if state.1.load(Ordering::Acquire) => {
            let mut status = WindowsLivePublisherStatus::idle();
            status.state = "starting";
            status.message = "Acquiring an authorized display publisher lease.".into();
            Ok(status)
        }
        None => state
            .4
            .lock()
            .map_err(|_| "Windows live publisher status is unavailable.".into())
            .map(|status| {
                status
                    .clone()
                    .unwrap_or_else(WindowsLivePublisherStatus::idle)
            }),
    }
}

#[command]
pub async fn windows_live_publisher_start(
    state: State<'_, WindowsLivePublisherState>,
    capture: State<'_, WindowsCaptureState>,
    reviewer: State<'_, crate::reviewer_live::ReviewerLive>,
    session_id: String,
    recording_id: String,
    source_id: String,
    publish_microphone: bool,
    publish_camera: Option<bool>,
    publish_system_audio: Option<bool>,
) -> Result<WindowsLivePublisherStatus, String> {
    if reviewer.is_managed(&recording_id) {
        return Err("Use the current recording’s live viewing control.".into());
    }
    let publish_camera = publish_camera.unwrap_or(false);
    let publish_system_audio = publish_system_audio.unwrap_or(false);
    let _lifecycle = state.3.lock().await;
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    if source_id.trim().is_empty() {
        return Err("Choose a Windows display to publish.".into());
    }
    let terminal_generation = state.5.fetch_add(1, Ordering::AcqRel) + 1;
    let generation = state.2.load(Ordering::Acquire);
    let (lease_id, reservation_status, mut reservation) = {
        let mut task_state = state
            .0
            .lock()
            .map_err(|_| "Windows live publisher state is unavailable.")?;
        let _ = reap_finished_task(&mut task_state, &state.1, &state.4)?;
        if task_state.is_some() {
            return Err("A Windows live publisher is already active.".into());
        }
        state
            .1
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "A Windows live publisher is already starting or active.")?;
        let lease_id = Uuid::new_v4();
        let reservation_status = Arc::new(Mutex::new(WindowsLivePublisherStatus {
            state: "starting",
            session_id: Some(session_id.to_string()),
            lease_id: Some(lease_id.to_string()),
            room: None,
            expires_at: None,
            transport: "livekit-rust",
            source: windows_source_label(publish_microphone, publish_camera, publish_system_audio),
            display_id: Some(source_id.clone()),
            message: if publish_camera || publish_microphone || publish_system_audio {
                "Checking the host policy and recording your selected live-media consent before publisher start.".into()
            } else {
                "Acquiring a Windows display publisher lease.".into()
            },
            published_frames: 0,
            dropped_frames: 0,
            published_audio_frames: 0,
            dropped_audio_chunks: 0,
            published_system_audio_frames: 0,
            dropped_system_audio_chunks: 0,
            published_camera_frames: 0,
            dropped_camera_frames: 0,
            lease_release: "pending",
        }));
        let reservation = StartReservation {
            active: &state.1,
            session_id,
            lease_id,
            // The lease ID is client-generated, so cancellation can attempt
            // release even while the grant request is still being awaited.
            grant_obtained: true,
            stop: None,
            terminal: Arc::clone(&state.4),
            terminal_generation: Arc::clone(&state.5),
            generation: terminal_generation,
            status: Arc::clone(&reservation_status),
            committed: false,
        };
        *state
            .4
            .lock()
            .map_err(|_| "Windows live publisher status is unavailable.")? = Some(
            reservation_status
                .lock()
                .map_err(|_| "Windows live publisher status is unavailable.")?
                .clone(),
        );
        (lease_id, reservation_status, reservation)
    };

    if publish_microphone || publish_camera || publish_system_audio {
        let capabilities = crate::auth::fetch_session_capabilities(session_id).await?;
        if capabilities.session_id != session_id {
            return Err("The live-media policy belongs to a different session.".into());
        }
        if publish_microphone {
            if !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::Microphone)
            {
                return Err(
                    "The host policy does not allow live microphone publishing for this session."
                        .into(),
                );
            }
            live_publisher::record_microphone_consent(
                session_id,
                capabilities.live_media_policy.version,
            )
            .await?;
        } else {
            live_publisher::revoke_microphone_consent(session_id).await?;
        }
        if publish_camera {
            if !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::Camera)
            {
                return Err(
                    "The host policy does not allow live camera publishing for this session."
                        .into(),
                );
            }
            live_publisher::record_camera_consent(
                session_id,
                capabilities.live_media_policy.version,
            )
            .await?;
        } else {
            live_publisher::revoke_camera_consent(session_id).await?;
        }
        if publish_system_audio {
            if !capabilities
                .live_media_policy
                .allowed_sources
                .contains(&LiveMediaSource::SystemAudio)
            {
                return Err(
                    "The host policy does not allow live system-audio publishing for this session."
                        .into(),
                );
            }
            live_publisher::record_system_audio_consent(
                session_id,
                capabilities.live_media_policy.version,
            )
            .await?;
        } else {
            live_publisher::revoke_system_audio_consent(session_id).await?;
        }
    } else {
        // A display-only start must not reuse consent from an earlier run.
        live_publisher::revoke_microphone_consent(session_id).await?;
        live_publisher::revoke_camera_consent(session_id).await?;
        live_publisher::revoke_system_audio_consent(session_id).await?;
    }

    let grant = match live_publisher::request_publisher_grant(session_id, lease_id, false).await {
        Ok(grant) => grant,
        Err(error) => {
            return Err(format!(
                "{error} If the server granted a lease before the response failed, cleanup is best-effort and lease expiry is the fallback."
            ));
        }
    };
    if generation != state.2.load(Ordering::Acquire) {
        return Err("Windows live publisher start was canceled; cleanup is best-effort and lease expiry is the fallback.".into());
    }
    if !grant_matches_choice(
        &grant.publish_sources,
        publish_microphone,
        publish_camera,
        publish_system_audio,
    ) {
        return Err(
            "The publisher grant did not match the participant's live-media choice.".into(),
        );
    }
    let frames =
        windows_capture::take_live_frame_receiver(&capture, session_id, &recording_id, &source_id)
            .map_err(|error| {
                format!(
                "{error} The publisher lease is released best-effort; lease expiry is the fallback."
            )
            })?;
    let audio = if publish_microphone || publish_system_audio {
        Some(windows_capture::take_live_audio_receiver(&capture, session_id, &recording_id, publish_microphone, publish_system_audio).map_err(|error| {
            format!("{error} The publisher lease is released best-effort; lease expiry is the fallback.")
        })?)
    } else {
        None
    };
    let camera = if publish_camera {
        Some(windows_capture::take_live_camera_receiver(&capture, session_id, &recording_id).map_err(|error| {
            format!("{error} The publisher lease is released best-effort; lease expiry is the fallback.")
        })?)
    } else {
        None
    };
    let status = Arc::new(Mutex::new(WindowsLivePublisherStatus {
        state: "starting",
        session_id: Some(session_id.to_string()),
        lease_id: Some(lease_id.to_string()),
        room: Some(grant.room.clone()),
        expires_at: Some(grant.expires_at),
        transport: "livekit-rust",
        source: windows_source_label(publish_microphone, publish_camera, publish_system_audio),
        display_id: Some(source_id.clone()),
        message: "Connecting the selected display and explicitly consented live-media tracks."
            .into(),
        published_frames: 0,
        dropped_frames: 0,
        published_audio_frames: 0,
        dropped_audio_chunks: 0,
        published_system_audio_frames: 0,
        dropped_system_audio_chunks: 0,
        published_camera_frames: 0,
        dropped_camera_frames: 0,
        lease_release: "pending",
    }));
    reservation.status = Arc::clone(&status);
    *state
        .4
        .lock()
        .map_err(|_| "Windows live publisher status is unavailable.")? = Some(
        status
            .lock()
            .map_err(|_| "Windows live publisher status is unavailable.")?
            .clone(),
    );
    let (stop, stop_rx) = mpsc::channel();
    reservation.stop = Some(stop.clone());
    let worker_status = Arc::clone(&status);
    let worker = thread::Builder::new()
        .name("proctoring-windows-livekit".into())
        .spawn(move || {
            run_publisher(
                session_id,
                grant,
                frames,
                audio,
                camera,
                source_id,
                publish_microphone,
                publish_system_audio,
                stop_rx,
                worker_status,
            )
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => return Err(format!("Could not start Windows live publisher: {error}")),
    };
    // The worker owns lease release after this point.
    reservation.grant_obtained = false;
    let result = status
        .lock()
        .map_err(|_| "Windows live publisher status is unavailable.")?
        .clone();
    let mut task_state = state
        .0
        .lock()
        .map_err(|_| "Windows live publisher state is unavailable.")?;
    if task_state.is_some() || generation != state.2.load(Ordering::Acquire) {
        let _ = stop.send(());
        let _ = worker.join();
        return Err("Windows live publisher start was canceled or raced another start.".into());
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
pub async fn windows_live_publisher_stop(
    state: State<'_, WindowsLivePublisherState>,
) -> Result<WindowsLivePublisherStatus, String> {
    stop_publisher(state.inner()).await
}

pub async fn stop_for_capture(state: &WindowsLivePublisherState) -> Result<(), String> {
    stop_publisher(state).await.map(|_| ())
}

async fn stop_publisher(
    state: &WindowsLivePublisherState,
) -> Result<WindowsLivePublisherStatus, String> {
    state.2.fetch_add(1, Ordering::AcqRel);
    let _lifecycle = state.3.lock().await;
    let task = {
        let mut guard = state
            .0
            .lock()
            .map_err(|_| "Windows live publisher state is unavailable.")?;
        guard.take()
    };
    let Some(mut task) = task else {
        state.1.store(false, Ordering::Release);
        return state
            .4
            .lock()
            .map_err(|_| "Windows live publisher status is unavailable.".into())
            .map(|status| {
                status
                    .clone()
                    .unwrap_or_else(WindowsLivePublisherStatus::idle)
            });
    };
    let _ = task.stop.send(());
    if let Some(worker) = task.worker.take() {
        let joined = tokio::task::spawn_blocking(move || worker.join())
            .await
            .map_err(|_| "Windows live publisher stop worker failed.");
        if joined.is_err() || joined.is_ok_and(|result| result.is_err()) {
            if let Ok(mut status) = task.status.lock() {
                status.state = "release_unconfirmed";
                status.lease_release = "expiry_fallback";
                status.message = "Publisher worker stopped unexpectedly; server lease release was not confirmed and lease expiry is the fallback.".into();
            }
            state.1.store(false, Ordering::Release);
            let terminal = task
                .status
                .lock()
                .map(|status| status.clone())
                .map_err(|_| "Windows live publisher status is unavailable.")?;
            *state
                .4
                .lock()
                .map_err(|_| "Windows live publisher status is unavailable.")? = Some(terminal);
            return Err("Windows live publisher worker panicked; the lease expires server-side if release was not completed.".into());
        }
    }
    let _ = task.session_id;
    state.1.store(false, Ordering::Release);
    let stopped = task
        .status
        .lock()
        .map(|status| status.clone())
        .map_err(|_| "Windows live publisher status is unavailable.")?;
    *state
        .4
        .lock()
        .map_err(|_| "Windows live publisher status is unavailable.")? = Some(stopped.clone());
    Ok(stopped)
}

fn reap_finished_task(
    guard: &mut Option<PublisherTask>,
    active: &AtomicBool,
    terminal: &Arc<Mutex<Option<WindowsLivePublisherStatus>>>,
) -> Result<bool, String> {
    if guard
        .as_ref()
        .is_some_and(|task| task.worker.as_ref().is_some_and(JoinHandle::is_finished))
    {
        if let Some(mut task) = guard.take() {
            let joined = task
                .worker
                .take()
                .is_none_or(|worker| worker.join().is_ok());
            if let Ok(mut status) = task.status.lock() {
                if !joined {
                    status.state = "release_unconfirmed";
                    status.lease_release = "expiry_fallback";
                    status.message = "Publisher worker stopped unexpectedly; server lease release was not confirmed and lease expiry is the fallback.".into();
                }
                if let Ok(mut cached) = terminal.lock() {
                    *cached = Some(status.clone());
                }
            }
            active.store(false, Ordering::Release);
            if !joined {
                return Err("Windows live publisher worker panicked; the lease expires server-side if release was not completed.".into());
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
    camera: Option<LiveFrameReceiver>,
    source_id: String,
    publish_microphone: bool,
    publish_system_audio: bool,
    stop: mpsc::Receiver<()>,
    status: Arc<Mutex<WindowsLivePublisherStatus>>,
) {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            set_failed(&status, "Could not initialize the native LiveKit runtime.");
            release_and_report(session_id, grant.lease_id, &status);
            return;
        }
    };
    let first_deadline = Instant::now() + FRAME_WAIT_DEADLINE;
    let first_frame = loop {
        if stop_requested(&stop) {
            release_and_report(session_id, grant.lease_id, &status);
            set_stopped(&status);
            return;
        }
        match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) if frame.source_id == source_id => break frame,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                release_and_report(session_id, grant.lease_id, &status);
                set_stopped(&status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= first_deadline => {
                set_failed(
                    &status,
                    "No Windows display frame arrived before startup deadline.",
                );
                release_and_report(session_id, grant.lease_id, &status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let Some(resolution) = bounded_resolution(first_frame.width, first_frame.height) else {
        set_failed(&status, "Windows returned invalid display dimensions.");
        release_and_report(session_id, grant.lease_id, &status);
        return;
    };
    let first_camera = if let Some(receiver) = camera.as_ref() {
        let mut first_camera = None;
        while first_camera.is_none() && Instant::now() < first_deadline {
            if stop_requested(&stop) || !receiver.is_active() {
                break;
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(frame) => first_camera = Some(frame),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        match first_camera {
            Some(frame) => Some(frame),
            None => {
                set_failed(
                    &status,
                    "No Windows camera frame arrived before the startup deadline.",
                );
                release_and_report(session_id, grant.lease_id, &status);
                return;
            }
        }
    } else {
        None
    };
    let camera_resolution = first_camera
        .as_ref()
        .and_then(|frame| bounded_resolution(frame.width, frame.height));
    if camera.is_some() && camera_resolution.is_none() {
        set_failed(&status, "Windows returned invalid camera dimensions.");
        release_and_report(session_id, grant.lease_id, &status);
        return;
    }
    let mut connected = match runtime.block_on(connect_room(
        &grant,
        &resolution,
        camera_resolution.as_ref(),
        publish_microphone,
        camera.is_some(),
        publish_system_audio,
    )) {
        Ok(connected) => connected,
        Err(()) => {
            set_failed(
                &status,
                "Could not connect the authorized Windows display publisher.",
            );
            release_and_report(session_id, grant.lease_id, &status);
            return;
        }
    };
    let mut last_sent = Instant::now() - TARGET_FPS;
    let mut last_camera_sent = Instant::now() - TARGET_FPS;
    let mut next_renewal = Instant::now() + RENEW_EVERY;
    let mut published = 0_u64;
    let mut dropped = first_frame.dropped_before;
    let mut published_audio = 0_u64;
    let mut dropped_audio = 0_u64;
    let mut published_system_audio = 0_u64;
    let mut dropped_system_audio = 0_u64;
    let mut published_camera = 0_u64;
    let mut dropped_camera = first_camera
        .as_ref()
        .map_or(0, |frame| frame.dropped_before);
    let mut microphone_assembler = LiveAudioFrameAssembler::default();
    let mut system_audio_assembler = LiveAudioFrameAssembler::default();
    let mut pending = Some(first_frame);
    let mut pending_camera = first_camera;
    'publisher: loop {
        if stop_requested(&stop) {
            break;
        }
        if !frames.is_active()
            || camera
                .as_ref()
                .is_some_and(|receiver| !receiver.is_active())
        {
            break;
        }
        if unix_time().is_none_or(|now| now >= grant.expires_at || now >= grant.token_expires_at) {
            set_failed(
                &status,
                "The Windows live publisher grant reached its deadline.",
            );
            break;
        }
        if Instant::now() >= next_renewal {
            match runtime.block_on(live_publisher::request_publisher_grant(
                session_id,
                grant.lease_id,
                true,
            )) {
                Ok(next_grant) => {
                    let _ = runtime.block_on(connected.0.close());
                    grant = next_grant;
                    match runtime.block_on(connect_room(
                        &grant,
                        &resolution,
                        camera_resolution.as_ref(),
                        publish_microphone,
                        camera.is_some(),
                        publish_system_audio,
                    )) {
                        Ok(next_room) => connected = next_room,
                        Err(()) => {
                            set_failed(
                                &status,
                                "LiveKit reconnect failed while renewing the Windows publisher grant.",
                            );
                            break;
                        }
                    }
                    next_renewal = Instant::now() + RENEW_EVERY;
                }
                Err(_) => {
                    set_failed(
                        &status,
                        "No authorized viewers remain, or the Windows publisher grant was revoked.",
                    );
                    break;
                }
            }
        }
        if let Some(receiver) = audio.as_ref() {
            dropped_audio = dropped_audio.saturating_add(receiver.take_dropped());
            for _ in 0..10 {
                match receiver.try_recv() {
                    Ok(chunk) => {
                        let (source, assembler) = match chunk.source {
                            LiveAudioSource::Microphone => {
                                (connected.3.as_ref(), &mut microphone_assembler)
                            }
                            LiveAudioSource::SystemAudio => {
                                (connected.4.as_ref(), &mut system_audio_assembler)
                            }
                        };
                        if let Some(source) = source {
                            let frames = match microphone_frames(assembler, &chunk) {
                                Ok(frames) => frames,
                                Err(()) => {
                                    match chunk.source {
                                        LiveAudioSource::Microphone => {
                                            dropped_audio = dropped_audio.saturating_add(1)
                                        }
                                        LiveAudioSource::SystemAudio => {
                                            dropped_system_audio =
                                                dropped_system_audio.saturating_add(1)
                                        }
                                    }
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
                                    match chunk.source {
                                        LiveAudioSource::Microphone => {
                                            published_audio = published_audio.saturating_add(1)
                                        }
                                        LiveAudioSource::SystemAudio => {
                                            published_system_audio =
                                                published_system_audio.saturating_add(1)
                                        }
                                    }
                                } else {
                                    match chunk.source {
                                        LiveAudioSource::Microphone => {
                                            dropped_audio = dropped_audio.saturating_add(1)
                                        }
                                        LiveAudioSource::SystemAudio => {
                                            dropped_system_audio =
                                                dropped_system_audio.saturating_add(1)
                                        }
                                    }
                                }
                            }
                        } else {
                            match chunk.source {
                                LiveAudioSource::Microphone => {
                                    dropped_audio = dropped_audio.saturating_add(1)
                                }
                                LiveAudioSource::SystemAudio => {
                                    dropped_system_audio = dropped_system_audio.saturating_add(1)
                                }
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        set_failed(&status, "The bounded Windows live audio tap disconnected.");
                        break 'publisher;
                    }
                }
            }
        }
        if let Some(receiver) = camera.as_ref() {
            dropped_camera = dropped_camera.saturating_add(receiver.take_dropped());
            let frame = match pending_camera.take() {
                Some(frame) => Some(frame),
                None => match receiver.recv_timeout(Duration::ZERO) {
                    Ok(frame) => Some(frame),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        set_failed(&status, "The bounded Windows camera live tap disconnected.");
                        break 'publisher;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                },
            };
            if let Some(frame) = frame {
                dropped_camera = dropped_camera.saturating_add(frame.dropped_before);
                if last_camera_sent.elapsed() >= TARGET_FPS {
                    if let (Some(source), Some(resolution)) =
                        (connected.2.as_ref(), camera_resolution.as_ref())
                    {
                        let Some(buffer) = frame_to_i420(&frame, resolution) else {
                            dropped_camera = dropped_camera.saturating_add(1);
                            continue;
                        };
                        let mut video_frame =
                            VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                        video_frame.timestamp_us =
                            (frame.timestamp_ns / 1_000).min(i64::MAX as u64) as i64;
                        if receiver
                            .with_active(|| source.capture_frame(&video_frame))
                            .unwrap_or(false)
                        {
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
            }
        }
        dropped = dropped.saturating_add(frames.take_dropped());
        let frame = match pending.take() {
            Some(frame) => Some(frame),
            None => match frames.recv_timeout(Duration::from_millis(40)) {
                Ok(frame) => Some(frame),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            },
        };
        if let Some(frame) = frame {
            dropped = dropped.saturating_add(frame.dropped_before);
            if frame.source_id != source_id || !supported_pixel_format(&frame.pixel_format) {
                dropped = dropped.saturating_add(1);
                continue;
            }
            if last_sent.elapsed() < TARGET_FPS {
                dropped = dropped.saturating_add(1);
                continue;
            }
            match frame_to_i420(&frame, &resolution) {
                Some(buffer) => {
                    let mut video_frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                    video_frame.timestamp_us =
                        (frame.timestamp_ns / 1_000).min(i64::MAX as u64) as i64;
                    if frames
                        .with_active(|| connected.1.capture_frame(&video_frame))
                        .unwrap_or(false)
                    {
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
                    "Publishing Windows display {source_id}{}{}{}.",
                    if audio.is_some() {
                        " and consented microphone audio"
                    } else {
                        ""
                    },
                    if camera.is_some() {
                        " and consented camera video"
                    } else {
                        ""
                    },
                    if publish_system_audio {
                        " and consented system audio"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    let _ = runtime.block_on(connected.0.close());
    release_and_report(session_id, grant.lease_id, &status);
    set_stopped(&status);
}

type ConnectedRoom = (
    Room,
    NativeVideoSource,
    Option<NativeVideoSource>,
    Option<NativeAudioSource>,
    Option<NativeAudioSource>,
);

async fn connect_room(
    grant: &PublisherGrant,
    resolution: &VideoResolution,
    camera_resolution: Option<&VideoResolution>,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> Result<ConnectedRoom, ()> {
    if !grant_matches_choice(
        &grant.publish_sources,
        publish_microphone,
        publish_camera,
        publish_system_audio,
    ) {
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
                source: TrackSource::Screenshare,
                ..Default::default()
            },
        )
        .await
        .map_err(|_| ())?;
    let camera = if let Some(resolution) = camera_resolution {
        if !publish_camera {
            return Err(());
        }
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
    } else if publish_camera {
        return Err(());
    } else {
        None
    };
    let microphone = if publish_microphone {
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
                    source: TrackSource::ScreenshareAudio,
                    ..Default::default()
                },
            )
            .await
            .map_err(|_| ())?;
        Some(source)
    } else {
        None
    };
    Ok((room, source, camera, microphone, system_audio))
}

fn grant_matches_choice(
    sources: &[String],
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> bool {
    let mut actual = sources.to_vec();
    actual.sort_unstable();
    let mut expected = if publish_microphone {
        vec!["microphone".to_owned(), "screen_share".to_owned()]
    } else {
        vec!["screen_share".to_owned()]
    };
    if publish_camera {
        expected.push("camera".to_owned());
    }
    if publish_system_audio {
        expected.push("screen_share_audio".to_owned());
    }
    expected.sort_unstable();
    actual == expected
}

fn windows_source_label(
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> &'static str {
    match (publish_microphone, publish_camera, publish_system_audio) {
        (false, false, false) => "windows-graphics-capture-display-only",
        (true, false, false) => "windows-display-and-microphone",
        (false, true, false) => "windows-display-and-camera",
        (true, true, false) => "windows-display-camera-and-microphone",
        (false, false, true) => "windows-display-and-system-audio",
        (true, false, true) => "windows-display-microphone-and-system-audio",
        (false, true, true) => "windows-display-camera-and-system-audio",
        (true, true, true) => "windows-display-camera-microphone-and-system-audio",
    }
}

#[cfg(test)]
mod tests {
    use super::grant_matches_choice;

    fn sources(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn publisher_grant_must_match_exact_consent_choices() {
        assert!(grant_matches_choice(
            &sources(&["screen_share"]),
            false,
            false,
            false
        ));
        assert!(grant_matches_choice(
            &sources(&["screen_share", "microphone"]),
            true,
            false,
            false
        ));
        assert!(grant_matches_choice(
            &sources(&["screen_share", "camera"]),
            false,
            true,
            false
        ));
        assert!(grant_matches_choice(
            &sources(&["screen_share", "screen_share_audio"]),
            false,
            false,
            true
        ));
        assert!(grant_matches_choice(
            &sources(&["screen_share", "camera", "microphone", "screen_share_audio"]),
            true,
            true,
            true
        ));
        assert!(!grant_matches_choice(
            &sources(&["screen_share", "camera"]),
            false,
            false,
            false
        ));
        assert!(!grant_matches_choice(
            &sources(&["screen_share", "screen_share_audio"]),
            false,
            false,
            false
        ));
        assert!(!grant_matches_choice(
            &sources(&["screen_share", "camera", "microphone"]),
            false,
            true,
            false
        ));
        assert!(!grant_matches_choice(
            &sources(&["screen_share", "screen_share_audio", "screen_share_audio"]),
            false,
            false,
            true
        ));
    }
}

fn microphone_frames(
    assembler: &mut LiveAudioFrameAssembler,
    chunk: &LiveAudioChunk,
) -> Result<Vec<proctoring_client_core::live_audio::TimedMonoFrame>, ()> {
    assembler
        .push(
            chunk.timestamp_ns,
            chunk.sample_rate,
            chunk.channels,
            chunk.bits_per_sample,
            match chunk.sample_type {
                proctoring_windows_capture::AudioSampleType::PcmInteger => PcmSampleFormat::Integer,
                proctoring_windows_capture::AudioSampleType::IeeeFloat => PcmSampleFormat::Float,
            },
            chunk.block_align,
            &chunk.samples,
        )
        .map_err(|_| ())
}

fn bounded_resolution(width: u32, height: u32) -> Option<VideoResolution> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let scale = (MAX_WIDTH as f64 / width as f64)
        .min(MAX_HEIGHT as f64 / height as f64)
        .min(1.0);
    let even = |value: f64| ((value.floor() as u32).max(2)) & !1;
    Some(VideoResolution {
        width: even(width as f64 * scale),
        height: even(height as f64 * scale),
    })
}

fn frame_to_i420(frame: &LiveDisplayFrame, resolution: &VideoResolution) -> Option<I420Buffer> {
    let width = usize::try_from(frame.width).ok()?;
    let height = usize::try_from(frame.height).ok()?;
    let stride = usize::try_from(frame.row_pitch).ok()?;
    let target_width = usize::try_from(resolution.width).ok()?;
    let target_height = usize::try_from(resolution.height).ok()?;
    if width > 8192
        || height > 8192
        || stride < width.checked_mul(4)?
        || frame.pixels.len() < stride.checked_mul(height)?
        || target_width % 2 != 0
        || target_height % 2 != 0
    {
        return None;
    }
    let rgba = frame.pixel_format.to_ascii_uppercase().contains("RGBA");
    let mut output = I420Buffer::new_black(resolution.width, resolution.height);
    let (stride_y, stride_u, stride_v) = output.strides();
    let (y_plane, u_plane, v_plane) = output.data_mut();
    let rgb = |x: usize, y: usize| {
        let offset = (y * height / target_height) * stride + (x * width / target_width) * 4;
        let pixel = &frame.pixels[offset..offset + 4];
        if rgba {
            (pixel[0] as f32, pixel[1] as f32, pixel[2] as f32)
        } else {
            (pixel[2] as f32, pixel[1] as f32, pixel[0] as f32)
        }
    };
    for y in 0..target_height {
        for x in 0..target_width {
            let (r, g, b) = rgb(x, y);
            y_plane[y * stride_y as usize + x] =
                (0.257 * r + 0.504 * g + 0.098 * b + 16.0).clamp(0.0, 255.0) as u8;
        }
    }
    for y in (0..target_height).step_by(2) {
        for x in (0..target_width).step_by(2) {
            let (r, g, b) = rgb(x, y);
            let u = (-0.148 * r - 0.291 * g + 0.439 * b + 128.0).clamp(0.0, 255.0) as u8;
            let v = (0.439 * r - 0.368 * g - 0.071 * b + 128.0).clamp(0.0, 255.0) as u8;
            let chroma = (y / 2) * stride_u as usize + x / 2;
            u_plane[chroma] = u;
            v_plane[(y / 2) * stride_v as usize + x / 2] = v;
        }
    }
    Some(output)
}

fn supported_pixel_format(format: &str) -> bool {
    let format = format.to_ascii_uppercase();
    format.contains("BGRA") || format.contains("RGBA")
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

fn release_best_effort(session_id: Uuid, lease_id: Uuid) -> bool {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .is_some_and(|runtime| {
            runtime
                .block_on(live_publisher::release_publisher_lease(
                    session_id, lease_id,
                ))
                .is_ok()
        })
}

fn release_and_report(
    session_id: Uuid,
    lease_id: Uuid,
    status: &Arc<Mutex<WindowsLivePublisherStatus>>,
) {
    let confirmed = release_best_effort(session_id, lease_id);
    if let Ok(mut current) = status.lock() {
        current.lease_release = if confirmed {
            "confirmed"
        } else {
            "expiry_fallback"
        };
        if !confirmed {
            current.message = format!(
                "{} Server release was not confirmed; lease expiry is the fallback.",
                current.message
            );
        }
    }
}

fn set_failed(status: &Arc<Mutex<WindowsLivePublisherStatus>>, message: &str) {
    if let Ok(mut current) = status.lock() {
        current.state = "failed";
        current.message = message.into();
    }
}

fn set_stopped(status: &Arc<Mutex<WindowsLivePublisherStatus>>) {
    if let Ok(mut current) = status.lock() {
        if current.state != "failed" {
            if current.lease_release == "expiry_fallback" {
                current.state = "release_unconfirmed";
            } else {
                current.state = "idle";
                current.message = match current.source {
                    "windows-display-and-microphone" => "Live display and consented microphone publishing stopped; camera was not published.".into(),
                    "windows-display-and-camera" => "Live display and consented camera publishing stopped; microphone was not published.".into(),
                    "windows-display-camera-and-microphone" => "Live display, camera, and microphone publishing stopped.".into(),
                    "windows-display-and-system-audio" => "Live display and consented system-audio publishing stopped; camera and microphone were not published.".into(),
                    "windows-display-microphone-and-system-audio" => "Live display, microphone, and system-audio publishing stopped; camera was not published.".into(),
                    "windows-display-camera-and-system-audio" => "Live display, camera, and system-audio publishing stopped; microphone was not published.".into(),
                    "windows-display-camera-microphone-and-system-audio" => "Live display, camera, microphone, and system-audio publishing stopped.".into(),
                    _ => "Live display stopped. Camera and microphone were not published.".into(),
                };
            }
        }
    }
}
