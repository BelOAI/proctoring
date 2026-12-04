//! macOS display-only LiveKit publisher backed by the opt-in native BGRA frame
//! tap. The native tap and the Rust handoff are both bounded and are enabled
//! only after the server issues a scoped publisher lease.

use crate::{
    live_publisher::{self, PublisherGrant},
    macos_capture::{MacCaptureEngine, MacLiveAudio, MacLiveFrame},
    macos_capture_runtime::{MacCaptureState, MacLiveFrameFeed},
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
const CAMERA_TARGET_FPS: Duration = Duration::from_millis(100);
const RENEW_EVERY: Duration = Duration::from_secs(15);
const FIRST_FRAME_DEADLINE: Duration = Duration::from_secs(5);
const MAX_WIDTH: u32 = 1280;
const MAX_HEIGHT: u32 = 720;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub struct MacLivePublisherState {
    task: Mutex<Option<PublisherTask>>,
    starting: AtomicBool,
    generation: AtomicU64,
    terminal: Mutex<Option<MacLivePublisherStatus>>,
}

struct StartReservation<'a> {
    starting: &'a AtomicBool,
    session_id: Uuid,
    lease_id: Uuid,
    grant_obtained: bool,
    feed: Option<MacLiveFrameFeed>,
    committed: bool,
}

impl Drop for StartReservation<'_> {
    fn drop(&mut self) {
        self.starting.store(false, Ordering::Release);
        if self.committed {
            return;
        }
        if let Some(feed) = self.feed.take() {
            feed.disable();
        }
        if self.grant_obtained {
            let session_id = self.session_id;
            let lease_id = self.lease_id;
            let _ = thread::Builder::new()
                .name("proctoring-macos-live-start-cleanup".into())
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
    stop: mpsc::Sender<()>,
    status: Arc<Mutex<MacLivePublisherStatus>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacLivePublisherStatus {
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
    pub published_camera_frames: u64,
    pub dropped_camera_frames: u64,
    pub published_system_audio_frames: u64,
    pub dropped_system_audio_chunks: u64,
}

impl MacLivePublisherStatus {
    fn idle() -> Self {
        Self {
            state: "idle",
            session_id: None,
            lease_id: None,
            room: None,
            expires_at: None,
            transport: "livekit-rust",
            source: "screencapturekit-display-only",
            display_id: None,
            message: "Live display is off. Camera and audio are not published.".into(),
            published_frames: 0,
            dropped_frames: 0,
            published_audio_frames: 0,
            dropped_audio_chunks: 0,
            published_camera_frames: 0,
            dropped_camera_frames: 0,
            published_system_audio_frames: 0,
            dropped_system_audio_chunks: 0,
        }
    }
}

#[command]
pub fn mac_live_publisher_status(
    state: State<'_, MacLivePublisherState>,
) -> Result<MacLivePublisherStatus, String> {
    let guard = state
        .task
        .lock()
        .map_err(|_| "macOS live publisher state is unavailable.")?;
    match guard.as_ref() {
        Some(task) => task
            .status
            .lock()
            .map(|status| visible_status(&status))
            .map_err(|_| "macOS live publisher status is unavailable.".into()),
        None if state.starting.load(Ordering::Acquire) => {
            let mut status = MacLivePublisherStatus::idle();
            status.state = "starting";
            status.message = "Acquiring an authorized display publisher lease.".into();
            Ok(status)
        }
        None => Ok(terminal_status(&state.terminal)),
    }
}

#[command]
pub async fn mac_live_publisher_start(
    state: State<'_, MacLivePublisherState>,
    capture: State<'_, MacCaptureState>,
    reviewer: State<'_, crate::reviewer_live::ReviewerLive>,
    session_id: String,
    recording_id: String,
    source_id: String,
    publish_microphone: Option<bool>,
    publish_camera: Option<bool>,
    publish_system_audio: Option<bool>,
) -> Result<MacLivePublisherStatus, String> {
    if reviewer.is_managed(&recording_id) {
        return Err("Use the current recording’s live viewing control.".into());
    }
    if terminal_status(&state.terminal).state == "release_unconfirmed" {
        return Err("Wait for the previous sharing lease to end before sharing again.".into());
    }
    let publish_microphone = publish_microphone.unwrap_or(false);
    let publish_camera = publish_camera.unwrap_or(false);
    let publish_system_audio = publish_system_audio.unwrap_or(false);
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    if state
        .starting
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("A macOS live publisher is already starting.".into());
    }
    let generation = state.generation.load(Ordering::Acquire);
    let lease_id = Uuid::new_v4();
    let mut reservation = StartReservation {
        starting: &state.starting,
        session_id,
        lease_id,
        grant_obtained: false,
        feed: None,
        committed: false,
    };
    {
        let mut current = state
            .task
            .lock()
            .map_err(|_| "macOS live publisher state is unavailable.")?;
        if current
            .as_ref()
            .and_then(|task| task.status.lock().ok())
            .is_some_and(|status| visible_status(&status).state == "release_unconfirmed")
        {
            return Err("Wait for the previous sharing lease to end before sharing again.".into());
        }
        reap_finished(&mut current)?;
        if current.is_some() {
            return Err("A macOS live publisher is already active.".into());
        }
    }

    let capabilities = if publish_microphone || publish_camera || publish_system_audio {
        Some(crate::auth::fetch_session_capabilities(session_id).await?)
    } else {
        None
    };
    if let Some(capabilities) = capabilities.as_ref() {
        if capabilities.session_id != session_id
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
                "The host live-media policy does not allow the requested sources for this session."
                    .into(),
            );
        }
    }
    if publish_microphone {
        let capabilities = capabilities
            .as_ref()
            .expect("policy fetched for opted-in audio");
        live_publisher::record_microphone_consent(
            session_id,
            capabilities.live_media_policy.version,
        )
        .await?;
    } else {
        live_publisher::revoke_microphone_consent(session_id).await?;
    }
    if publish_camera {
        let capabilities = capabilities
            .as_ref()
            .expect("policy fetched for opted-in camera");
        live_publisher::record_camera_consent(session_id, capabilities.live_media_policy.version)
            .await?;
    } else {
        live_publisher::revoke_camera_consent(session_id).await?;
    }
    if publish_system_audio {
        let capabilities = capabilities
            .as_ref()
            .expect("policy fetched for opted-in system audio");
        live_publisher::record_system_audio_consent(
            session_id,
            capabilities.live_media_policy.version,
        )
        .await?;
    } else {
        live_publisher::revoke_system_audio_consent(session_id).await?;
    }
    reservation.grant_obtained = true;
    let grant = live_publisher::request_publisher_grant(session_id, lease_id, false).await?;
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
    if generation != state.generation.load(Ordering::Acquire) {
        return Err("macOS live publisher start was canceled.".into());
    }
    let feed = match capture
        .start_live_frame_feed(
            session_id,
            recording_id,
            source_id.clone(),
            publish_microphone,
            publish_camera,
            publish_system_audio,
        )
        .await
    {
        Ok(feed) => feed,
        Err(error) => return Err(error),
    };
    reservation.feed = Some(feed);
    if generation != state.generation.load(Ordering::Acquire) {
        return Err("macOS live publisher start was canceled.".into());
    }
    let status = Arc::new(Mutex::new(MacLivePublisherStatus {
        state: "starting",
        session_id: Some(session_id.to_string()),
        lease_id: Some(lease_id.to_string()),
        room: Some(grant.room.clone()),
        expires_at: Some(grant.expires_at),
        transport: "livekit-rust",
        source: mac_live_source_name(publish_microphone, publish_camera, publish_system_audio),
        display_id: Some(source_id.clone()),
        message: format!(
            "Connecting display{}{}{}.",
            if publish_microphone {
                " and consented microphone"
            } else {
                ""
            },
            if publish_camera {
                " and consented camera"
            } else {
                ""
            },
            if publish_system_audio {
                " and consented system audio"
            } else {
                ""
            }
        ),
        published_frames: 0,
        dropped_frames: 0,
        published_audio_frames: 0,
        dropped_audio_chunks: 0,
        published_camera_frames: 0,
        dropped_camera_frames: 0,
        published_system_audio_frames: 0,
        dropped_system_audio_chunks: 0,
    }));
    let (stop, stop_rx) = mpsc::channel();
    let worker_status = Arc::clone(&status);
    let feed = reservation
        .feed
        .take()
        .expect("live frame feed was installed before worker start");
    let worker = match thread::Builder::new()
        .name("proctoring-macos-livekit".into())
        .spawn(move || {
            run_publisher(
                session_id,
                grant,
                feed,
                publish_microphone,
                publish_camera,
                publish_system_audio,
                stop_rx,
                worker_status,
            )
        }) {
        Ok(worker) => worker,
        Err(error) => {
            return Err(format!(
                "Could not start macOS live publisher worker: {error}"
            ));
        }
    };
    // From this point the publisher worker owns lease release on every exit.
    reservation.grant_obtained = false;
    let result = status
        .lock()
        .map_err(|_| "macOS live publisher status is unavailable.")?
        .clone();
    let mut current = state
        .task
        .lock()
        .map_err(|_| "macOS live publisher state is unavailable.")?;
    if !state.starting.load(Ordering::Acquire)
        || current.is_some()
        || generation != state.generation.load(Ordering::Acquire)
    {
        let _ = stop.send(());
        let _ = worker.join();
        return Err("A macOS live publisher became active concurrently.".into());
    }
    *current = Some(PublisherTask {
        stop,
        status,
        worker: Some(worker),
    });
    reservation.committed = true;
    Ok(result)
}

fn mac_live_source_name(
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> &'static str {
    match (publish_microphone, publish_camera, publish_system_audio) {
        (false, false, false) => "screencapturekit-display-only",
        (true, false, false) => "screencapturekit-display-and-microphone",
        (false, true, false) => "screencapturekit-display-and-camera",
        (true, true, false) => "screencapturekit-display-microphone-and-camera",
        (false, false, true) => "screencapturekit-display-and-system-audio",
        (true, false, true) => "screencapturekit-display-microphone-and-system-audio",
        (false, true, true) => "screencapturekit-display-camera-and-system-audio",
        (true, true, true) => "screencapturekit-display-microphone-camera-and-system-audio",
    }
}

#[command]
pub async fn mac_live_publisher_stop(
    state: State<'_, MacLivePublisherState>,
) -> Result<MacLivePublisherStatus, String> {
    stop_publisher(&state).await
}

pub async fn stop_for_capture(state: &MacLivePublisherState) -> Result<(), String> {
    stop_publisher(state).await.map(|_| ())
}

async fn stop_publisher(state: &MacLivePublisherState) -> Result<MacLivePublisherStatus, String> {
    state.generation.fetch_add(1, Ordering::AcqRel);
    let task = {
        let mut current = state
            .task
            .lock()
            .map_err(|_| "macOS live publisher state is unavailable.")?;
        current.take()
    };
    let Some(mut task) = task else {
        return Ok(terminal_status(&state.terminal));
    };
    if let Ok(mut status) = task.status.lock() {
        if matches!(status.state, "starting" | "publishing") {
            status.state = "stopping";
        }
    }
    let _ = task.stop.send(());
    if let Some(worker) = task.worker.take() {
        tokio::task::spawn_blocking(move || worker.join())
            .await
            .map_err(|_| "macOS live publisher stop worker failed.")?
            .map_err(|_| "macOS live publisher worker panicked.")?;
    }
    remember_terminal(&state.terminal, &task.status)
}

fn reap_finished(current: &mut Option<PublisherTask>) -> Result<(), String> {
    if current
        .as_ref()
        .is_some_and(|task| task.worker.as_ref().is_some_and(JoinHandle::is_finished))
    {
        if let Some(mut task) = current.take() {
            if let Some(worker) = task.worker.take() {
                worker
                    .join()
                    .map_err(|_| "macOS live publisher worker panicked.")?;
            }
        }
    }
    Ok(())
}

fn run_publisher(
    session_id: Uuid,
    mut grant: PublisherGrant,
    feed: MacLiveFrameFeed,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
    stop: mpsc::Receiver<()>,
    status: Arc<Mutex<MacLivePublisherStatus>>,
) {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            set_failed(&status, "Could not initialize the native LiveKit runtime.");
            finish_feed(&feed);
            release_best_effort(session_id, grant.lease_id, &status);
            return;
        }
    };
    let first_deadline = Instant::now() + FIRST_FRAME_DEADLINE;
    let first_frame = loop {
        if stop_requested(&stop) {
            finish_feed(&feed);
            release_best_effort(session_id, grant.lease_id, &status);
            set_stopped(&status);
            return;
        }
        match feed.receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => break frame,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                finish_feed(&feed);
                release_best_effort(session_id, grant.lease_id, &status);
                set_stopped(&status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= first_deadline => {
                set_failed(
                    &status,
                    "No bounded ScreenCaptureKit display frame arrived before startup deadline.",
                );
                finish_feed(&feed);
                release_best_effort(session_id, grant.lease_id, &status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    if !valid_bgra(&first_frame) {
        set_failed(
            &status,
            "Native macOS live feed returned an invalid BGRA display frame.",
        );
        finish_feed(&feed);
        release_best_effort(session_id, grant.lease_id, &status);
        return;
    }
    let first_camera_frame = if publish_camera {
        let deadline = Instant::now() + FIRST_FRAME_DEADLINE;
        let Some(receiver) = feed.camera_receiver.as_ref() else {
            set_failed(&status, "The bounded macOS camera feed was not installed.");
            finish_feed(&feed);
            release_best_effort(session_id, grant.lease_id, &status);
            return;
        };
        loop {
            if stop_requested(&stop) {
                finish_feed(&feed);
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
                        "The bounded macOS camera feed disconnected during startup.",
                    );
                    finish_feed(&feed);
                    release_best_effort(session_id, grant.lease_id, &status);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    set_failed(
                        &status,
                        "No bounded AVFoundation camera frame arrived before startup deadline.",
                    );
                    finish_feed(&feed);
                    release_best_effort(session_id, grant.lease_id, &status);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    } else {
        None
    };
    let resolution = bounded_resolution(first_frame.width, first_frame.height);
    let display_source_id = first_frame.source_id.clone();
    let camera_resolution = first_camera_frame
        .as_ref()
        .map(|frame| bounded_resolution(frame.width, frame.height));
    let camera_source_id = first_camera_frame
        .as_ref()
        .map(|frame| frame.source_id.clone());
    let mut connected = match runtime.block_on(connect_room(
        &grant,
        &resolution,
        publish_microphone,
        publish_camera,
        publish_system_audio,
        camera_resolution.as_ref(),
    )) {
        Ok(room) => room,
        Err(_) => {
            set_failed(
                &status,
                "Could not connect the authorized macOS LiveKit publisher.",
            );
            finish_feed(&feed);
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
    let mut published_camera = 0_u64;
    let mut dropped_camera = first_camera_frame
        .as_ref()
        .map_or(0, |frame| frame.dropped_before);
    let mut published_system_audio = 0_u64;
    let mut dropped_system_audio = 0_u64;
    let mut last_camera_sent = Instant::now() - CAMERA_TARGET_FPS;
    let mut audio_assembler = LiveAudioFrameAssembler::default();
    let mut system_audio_assembler = LiveAudioFrameAssembler::default();
    let mut pending = Some(first_frame);
    let mut pending_camera = first_camera_frame;
    'publisher: loop {
        if stop_requested(&stop) || !feed.enabled.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        if unix_time().is_none_or(|now| now >= grant.expires_at || now >= grant.token_expires_at) {
            set_failed(
                &status,
                "The macOS live publisher grant reached its deadline.",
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
                    if !grant_matches_choice(
                        &next_grant.publish_sources,
                        publish_microphone,
                        publish_camera,
                        publish_system_audio,
                    ) {
                        set_failed(
                            &status,
                            "Renewed macOS publisher grant changed the selected media sources.",
                        );
                        break;
                    }
                    let _ = runtime.block_on(connected.0.close());
                    grant = next_grant;
                    match runtime.block_on(connect_room(
                        &grant,
                        &resolution,
                        publish_microphone,
                        publish_camera,
                        publish_system_audio,
                        camera_resolution.as_ref(),
                    )) {
                        Ok(next_room) => connected = next_room,
                        Err(_) => {
                            set_failed(
                                &status,
                                "LiveKit reconnect failed while renewing the macOS publisher grant.",
                            );
                            break;
                        }
                    }
                    next_renewal = Instant::now() + RENEW_EVERY;
                }
                Err(_) => {
                    set_failed(
                        &status,
                        "No active authorized viewers remain, or the macOS publisher grant was revoked.",
                    );
                    break;
                }
            }
        }
        if publish_camera {
            dropped_camera =
                dropped_camera.saturating_add(feed.camera_dropped.swap(0, Ordering::AcqRel));
            let Some(receiver) = feed.camera_receiver.as_ref() else {
                set_failed(&status, "The bounded macOS camera feed disappeared.");
                break;
            };
            for _ in 0..2 {
                let frame = match pending_camera.take() {
                    Some(frame) => Some(frame),
                    None => match receiver.try_recv() {
                        Ok(frame) => Some(frame),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            set_failed(&status, "The bounded macOS camera feed disconnected.");
                            break 'publisher;
                        }
                    },
                };
                let Some(frame) = frame else {
                    break;
                };
                dropped_camera = dropped_camera.saturating_add(frame.dropped_before);
                if !valid_camera_frame(&frame)
                    || Some(frame.source_id.as_str()) != camera_source_id.as_deref()
                    || MacCaptureEngine::host_time_nanoseconds()
                        .saturating_sub(frame.timestamp_nanoseconds)
                        > 1_000_000_000
                    || last_camera_sent.elapsed() < CAMERA_TARGET_FPS
                {
                    dropped_camera = dropped_camera.saturating_add(1);
                    continue;
                }
                let Some(camera_resolution) = camera_resolution.as_ref() else {
                    dropped_camera = dropped_camera.saturating_add(1);
                    continue;
                };
                if let (Some(buffer), Some(source)) = (
                    bgra_to_i420(&frame, camera_resolution),
                    connected.3.as_ref(),
                ) {
                    let mut live_frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                    live_frame.timestamp_us =
                        (frame.timestamp_nanoseconds / 1_000).min(i64::MAX as u64) as i64;
                    if source.capture_frame(&live_frame) {
                        published_camera = published_camera.saturating_add(1);
                        last_camera_sent = Instant::now();
                    } else {
                        dropped_camera = dropped_camera.saturating_add(1);
                    }
                } else {
                    dropped_camera = dropped_camera.saturating_add(1);
                }
            }
        }
        if let Some(receiver) = feed.audio_receiver.as_ref() {
            dropped_audio =
                dropped_audio.saturating_add(feed.audio_dropped.swap(0, Ordering::AcqRel));
            for _ in 0..8 {
                match receiver.try_recv() {
                    Ok(chunk) => {
                        dropped_audio = dropped_audio.saturating_add(chunk.dropped_before);
                        if let Some(source) = connected.2.as_ref() {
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
                        } else {
                            dropped_audio = dropped_audio.saturating_add(1);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        set_failed(
                            &status,
                            "The bounded macOS microphone live tap disconnected.",
                        );
                        break;
                    }
                }
            }
        }
        if let Some(receiver) = feed.system_audio_receiver.as_ref() {
            dropped_system_audio = dropped_system_audio
                .saturating_add(feed.system_audio_dropped.swap(0, Ordering::AcqRel));
            for _ in 0..8 {
                match receiver.try_recv() {
                    Ok(chunk) => {
                        dropped_system_audio =
                            dropped_system_audio.saturating_add(chunk.dropped_before);
                        if let Some(source) = connected.4.as_ref() {
                            let frames =
                                match microphone_frames(&mut system_audio_assembler, &chunk) {
                                    Ok(frames) => frames,
                                    Err(()) => {
                                        dropped_system_audio =
                                            dropped_system_audio.saturating_add(1);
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
                                    published_system_audio =
                                        published_system_audio.saturating_add(1);
                                } else {
                                    dropped_system_audio = dropped_system_audio.saturating_add(1);
                                }
                            }
                        } else {
                            dropped_system_audio = dropped_system_audio.saturating_add(1);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        set_failed(
                            &status,
                            "The bounded macOS system-audio live tap disconnected.",
                        );
                        break 'publisher;
                    }
                }
            }
        }
        let frame = match pending.take() {
            Some(frame) => Some(frame),
            None => match feed.receiver.recv_timeout(Duration::from_millis(40)) {
                Ok(frame) => Some(frame),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            },
        };
        if let Some(frame) = frame {
            dropped = dropped.saturating_add(frame.dropped_before);
            if stop_requested(&stop) || !feed.enabled.load(Ordering::Acquire) {
                break;
            }
            if !valid_bgra(&frame)
                || frame.source_id != display_source_id
                || MacCaptureEngine::host_time_nanoseconds()
                    .saturating_sub(frame.timestamp_nanoseconds)
                    > 1_000_000_000
                || last_sent.elapsed() < TARGET_FPS
            {
                dropped = dropped.saturating_add(1);
                continue;
            }
            match bgra_to_i420(&frame, &resolution) {
                Some(buffer) => {
                    let _submit_gate = feed
                        .submit_gate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if stop_requested(&stop) || !feed.enabled.load(Ordering::Acquire) {
                        break;
                    }
                    let mut live_frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
                    live_frame.timestamp_us =
                        (frame.timestamp_nanoseconds / 1_000).min(i64::MAX as u64) as i64;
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
                current.published_camera_frames = published_camera;
                current.dropped_camera_frames = dropped_camera;
                current.published_system_audio_frames = published_system_audio;
                current.dropped_system_audio_chunks = dropped_system_audio;
                current.message = format!(
                    "Publishing ScreenCaptureKit display{}{}{}.",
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
                    }
                );
            }
        }
    }
    let _ = runtime.block_on(connected.0.close());
    finish_feed(&feed);
    release_best_effort(session_id, grant.lease_id, &status);
    set_stopped(&status);
}

type ConnectedRoom = (
    Room,
    NativeVideoSource,
    Option<NativeAudioSource>,
    Option<NativeVideoSource>,
    Option<NativeAudioSource>,
);

async fn connect_room(
    grant: &PublisherGrant,
    resolution: &VideoResolution,
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
    camera_resolution: Option<&VideoResolution>,
) -> Result<ConnectedRoom, ()> {
    if !grant_matches_choice(
        &grant.publish_sources,
        publish_microphone,
        publish_camera,
        publish_system_audio,
    ) {
        return Err(());
    }
    if publish_camera != camera_resolution.is_some() {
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
    let camera = if let Some(resolution) = camera_resolution {
        let source = NativeVideoSource::new(resolution.clone(), false);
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
    Ok((room, source, microphone, camera, system_audio))
}

fn grant_matches_choice(
    sources: &[String],
    publish_microphone: bool,
    publish_camera: bool,
    publish_system_audio: bool,
) -> bool {
    let mut actual = sources.to_vec();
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

fn valid_camera_frame(frame: &MacLiveFrame) -> bool {
    let row = frame.bytes_per_row as usize;
    let height = frame.height as usize;
    let width = frame.width as usize;
    frame.source_id.starts_with("camera:")
        && width > 0
        && height > 0
        && width <= 8_192
        && height <= 8_192
        && row >= width.saturating_mul(4)
        && row.saturating_mul(height) == frame.pixels.len()
        && frame.pixels.len() <= 32 * 1024 * 1024
}

fn microphone_frames(
    assembler: &mut LiveAudioFrameAssembler,
    chunk: &MacLiveAudio,
) -> Result<Vec<proctoring_client_core::live_audio::TimedMonoFrame>, ()> {
    assembler
        .push(
            chunk.timestamp_nanoseconds,
            chunk.sample_rate,
            chunk.channels,
            chunk.bits_per_sample,
            if chunk.is_float {
                PcmSampleFormat::Float
            } else {
                PcmSampleFormat::Integer
            },
            chunk.block_align,
            &chunk.samples,
        )
        .map_err(|_| ())
}

fn valid_bgra(frame: &MacLiveFrame) -> bool {
    let row = frame.bytes_per_row as usize;
    let height = frame.height as usize;
    let width = frame.width as usize;
    frame.source_id.starts_with("display:")
        && width > 0
        && height > 0
        && width <= 16_384
        && height <= 16_384
        && row >= width.saturating_mul(4)
        && row.saturating_mul(height) == frame.pixels.len()
        && frame.pixels.len() <= MAX_FRAME_BYTES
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

fn bgra_to_i420(frame: &MacLiveFrame, resolution: &VideoResolution) -> Option<I420Buffer> {
    let source_width = frame.width as usize;
    let source_height = frame.height as usize;
    let stride = frame.bytes_per_row as usize;
    let target_width = resolution.width as usize;
    let target_height = resolution.height as usize;
    if !valid_bgra(frame) || target_width % 2 != 0 || target_height % 2 != 0 {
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
            let chroma = (y / 2) * stride_u as usize + x / 2;
            u_plane[chroma] = (-0.148 * r - 0.291 * g + 0.439 * b + 128.0).clamp(0.0, 255.0) as u8;
            v_plane[(y / 2) * stride_v as usize + x / 2] =
                (0.439 * r - 0.368 * g - 0.071 * b + 128.0).clamp(0.0, 255.0) as u8;
        }
    }
    Some(output)
}

fn finish_feed(feed: &MacLiveFrameFeed) {
    feed.enabled
        .store(false, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
mod live_microphone_tests {
    use super::grant_matches_choice;

    #[test]
    fn publisher_grant_must_match_explicit_microphone_choice() {
        assert!(grant_matches_choice(
            &["screen_share".into()],
            false,
            false,
            false
        ));
        assert!(!grant_matches_choice(
            &["screen_share".into(), "microphone".into()],
            false,
            false,
            false
        ));
        assert!(grant_matches_choice(
            &["microphone".into(), "screen_share".into()],
            true,
            false,
            false
        ));
        assert!(!grant_matches_choice(
            &["screen_share".into(), "microphone".into(), "camera".into()],
            true,
            false,
            false
        ));
        assert!(grant_matches_choice(
            &["screen_share".into(), "camera".into()],
            false,
            true,
            false
        ));
        assert!(grant_matches_choice(
            &["camera".into(), "microphone".into(), "screen_share".into()],
            true,
            true,
            false
        ));
        assert!(grant_matches_choice(
            &["screen_share".into(), "screen_share_audio".into()],
            false,
            false,
            true
        ));
        assert!(!grant_matches_choice(
            &["screen_share".into(), "screen_share_audio".into()],
            false,
            false,
            false
        ));
        assert!(grant_matches_choice(
            &[
                "camera".into(),
                "microphone".into(),
                "screen_share".into(),
                "screen_share_audio".into()
            ],
            true,
            true,
            true
        ));
    }
}

fn stop_requested(stop: &mpsc::Receiver<()>) -> bool {
    matches!(
        stop.try_recv(),
        Ok(()) | Err(mpsc::TryRecvError::Disconnected)
    )
}

fn unix_time() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs() as i64)
}

fn release_best_effort(session_id: Uuid, lease_id: Uuid, status: &Mutex<MacLivePublisherStatus>) {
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

fn visible_status(status: &MacLivePublisherStatus) -> MacLivePublisherStatus {
    if status.state == "release_unconfirmed"
        && status
            .expires_at
            .is_some_and(|end| end <= crate::unix_time().unwrap_or_default())
    {
        MacLivePublisherStatus::idle()
    } else {
        status.clone()
    }
}

fn terminal_status(terminal: &Mutex<Option<MacLivePublisherStatus>>) -> MacLivePublisherStatus {
    terminal
        .lock()
        .ok()
        .and_then(|stored| stored.as_ref().map(visible_status))
        .unwrap_or_else(MacLivePublisherStatus::idle)
}

fn remember_terminal(
    terminal: &Mutex<Option<MacLivePublisherStatus>>,
    task: &Mutex<MacLivePublisherStatus>,
) -> Result<MacLivePublisherStatus, String> {
    let status = task.lock().map_err(|_| "Sharing status is unavailable.")?;
    let next = if status.state == "release_unconfirmed" {
        visible_status(&status)
    } else {
        MacLivePublisherStatus::idle()
    };
    *terminal
        .lock()
        .map_err(|_| "Sharing status is unavailable.")? =
        (next.state != "idle").then(|| next.clone());
    Ok(next)
}

fn set_failed(status: &Arc<Mutex<MacLivePublisherStatus>>, message: &str) {
    if let Ok(mut current) = status.lock() {
        current.state = "failed";
        current.message = message.into();
    }
}

fn set_stopped(status: &Arc<Mutex<MacLivePublisherStatus>>) {
    if let Ok(mut current) = status.lock() {
        if !matches!(current.state, "failed" | "release_unconfirmed") {
            current.state = "idle";
            current.message = "Live publisher stopped.".into();
        }
    }
}
