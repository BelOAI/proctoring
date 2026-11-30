//! Wayland display-only LiveKit publisher.
//!
//! This path consumes a separate, two-frame bounded tap of the existing
//! PipeWire capture. It never captures audio or a camera and never blocks the
//! recording worker when the publisher is slow. It is enabled only while a
//! recording is active; closing the capture feed, reaching a lease/deadline,
//! or an explicit stop closes the room and releases the server lease.

use crate::{
    linux_capture::{self, LinuxCaptureState, LiveFrameReceiver},
    live_publisher::{self, PublisherGrant},
};
use livekit::{
    options::TrackPublishOptions,
    prelude::{LocalTrack, LocalVideoTrack, Room, RoomOptions, TrackSource},
    webrtc::{
        video_frame::{I420Buffer, VideoFrame, VideoRotation},
        video_source::{native::NativeVideoSource, RtcVideoSource, VideoResolution},
    },
};
use proctoring_linux_capture::VideoFrame as PipeWireFrame;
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
pub struct LinuxLivePublisherState(Mutex<Option<PublisherTask>>, AtomicBool, AtomicU64);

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
    pub message: String,
    pub published_frames: u64,
    pub dropped_frames: u64,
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
            source: "wayland-display-only",
            message: "Live display is off. No camera or audio is published.".into(),
            published_frames: 0,
            dropped_frames: 0,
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
            .map(|status| status.clone())
            .map_err(|_| "Linux live publisher status is unavailable.".into()),
        None if state.1.load(Ordering::Acquire) => {
            let mut status = LinuxLivePublisherStatus::idle();
            status.state = "starting";
            status.message = "Acquiring an authorized display publisher lease.".into();
            Ok(status)
        }
        None => Ok(LinuxLivePublisherStatus::idle()),
    }
}

#[command]
pub async fn linux_live_publisher_start(
    state: State<'_, LinuxLivePublisherState>,
    capture: State<'_, LinuxCaptureState>,
    session_id: String,
) -> Result<LinuxLivePublisherStatus, String> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let generation = state.2.load(Ordering::Acquire);
    {
        let mut task_state = state
            .0
            .lock()
            .map_err(|_| "Linux live publisher state is unavailable.")?;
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
    let grant = match live_publisher::request_publisher_grant(session_id, lease_id, false).await {
        Ok(grant) => grant,
        Err(error) => {
            state.1.store(false, Ordering::Release);
            return Err(error);
        }
    };
    reservation.grant_obtained = true;
    if generation != state.2.load(Ordering::Acquire) {
        return Err("Live publisher start was canceled.".into());
    }
    // Acquire authorization before consuming the one-use receiver. A failed
    // viewer/entitlement check therefore does not disable a later retry.
    let frames = match linux_capture::take_live_frame_receiver(&capture, session_id) {
        Ok(frames) => frames,
        Err(error) => return Err(error),
    };
    let status = Arc::new(Mutex::new(LinuxLivePublisherStatus {
        state: "starting",
        session_id: Some(session_id.to_string()),
        lease_id: Some(lease_id.to_string()),
        room: Some(grant.room.clone()),
        expires_at: Some(grant.expires_at),
        transport: "livekit-rust",
        source: "wayland-display-only",
        message: "Connecting a display-only track. Camera and audio are not published.".into(),
        published_frames: 0,
        dropped_frames: 0,
    }));
    let (stop, stop_rx) = mpsc::channel();
    reservation.stop = Some(stop.clone());
    let worker_status = Arc::clone(&status);
    let worker = thread::Builder::new()
        .name("proctoring-linux-livekit".into())
        .spawn(move || {
            run_publisher(session_id, grant, frames, stop_rx, worker_status);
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
        return Ok(LinuxLivePublisherStatus::idle());
    };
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
    join_result.map(|()| LinuxLivePublisherStatus::idle())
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
    stop: mpsc::Receiver<()>,
    status: Arc<Mutex<LinuxLivePublisherStatus>>,
) {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            set_failed(&status, "Could not initialize the native LiveKit runtime.");
            release_best_effort(session_id, grant.lease_id);
            return;
        }
    };
    let deadline = Instant::now() + FRAME_WAIT_DEADLINE;
    let first_frame = loop {
        if stop_requested(&stop) {
            release_best_effort(session_id, grant.lease_id);
            set_stopped(&status);
            return;
        }
        match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => break frame,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                release_best_effort(session_id, grant.lease_id);
                set_stopped(&status);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                set_failed(
                    &status,
                    "No bounded Wayland display frame arrived before startup deadline.",
                );
                release_best_effort(session_id, grant.lease_id);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    if !is_bgra(&first_frame.pixel_format) || first_frame.width == 0 || first_frame.height == 0 {
        set_failed(
            &status,
            "PipeWire returned an unsupported display frame format.",
        );
        release_best_effort(session_id, grant.lease_id);
        return;
    }
    let resolution = bounded_resolution(first_frame.width, first_frame.height);
    let display_source_id = first_frame.source_id.clone();
    let mut connected =
        match runtime.block_on(connect_room(&grant, &resolution, &display_source_id)) {
            Ok(connected) => connected,
            Err(_) => {
                set_failed(
                    &status,
                    "Could not connect the authorized LiveKit display publisher.",
                );
                release_best_effort(session_id, grant.lease_id);
                return;
            }
        };
    let mut last_sent = Instant::now() - TARGET_FPS;
    let mut next_renewal = Instant::now() + RENEW_EVERY;
    let mut published = 0_u64;
    let mut dropped = first_frame.dropped_before;
    let mut pending = Some(first_frame);
    loop {
        if stop_requested(&stop) {
            break;
        }
        if !frames.is_active() {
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
                    let _ = runtime.block_on(connected.0.close());
                    grant = next_grant;
                    match runtime.block_on(connect_room(&grant, &resolution, &display_source_id)) {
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
                current.message =
                    "Publishing Wayland display video only. Camera and audio are not published."
                        .into();
            }
        }
    }
    let _ = runtime.block_on(connected.0.close());
    release_best_effort(session_id, grant.lease_id);
    set_stopped(&status);
}

type ConnectedRoom = (Room, NativeVideoSource, String);

async fn connect_room(
    grant: &PublisherGrant,
    resolution: &VideoResolution,
    display_source_id: &str,
) -> Result<ConnectedRoom, ()> {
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
    Ok((room, source, display_source_id.to_owned()))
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

fn release_best_effort(session_id: Uuid, lease_id: Uuid) {
    if let Ok(runtime) = Builder::new_current_thread().enable_all().build() {
        let _ = runtime.block_on(live_publisher::release_publisher_lease(
            session_id, lease_id,
        ));
    }
}

fn set_failed(status: &Arc<Mutex<LinuxLivePublisherStatus>>, message: &str) {
    if let Ok(mut current) = status.lock() {
        current.state = "failed";
        current.message = message.into();
    }
}

fn set_stopped(status: &Arc<Mutex<LinuxLivePublisherStatus>>) {
    if let Ok(mut current) = status.lock() {
        if current.state != "failed" {
            current.state = "idle";
            current.message = "Live display stopped. Camera and audio were not published.".into();
        }
    }
}
