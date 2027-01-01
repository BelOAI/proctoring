//! PipeWire ingestion for portal-authorized monitor streams.
//!
//! All PipeWire objects are created and destroyed on one control thread. The
//! PipeWire callbacks only copy bounded frame payloads into a bounded channel;
//! downstream encoding and disk I/O belong to another worker.

use crate::{CaptureError, PortalStream, SessionClock};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use pipewire as pw;
use pw::types::ObjectType;
use pw::{properties::properties, spa};
use spa::pod::Pod;
use std::{
    ops::Range,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thiserror::Error;

const DEFAULT_FRAME_QUEUE: usize = 3;
const CAMERA_FRAME_QUEUE: usize = 2;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const CAMERA_DISCOVERY_DEADLINE: Duration = Duration::from_secs(5);
const CAMERA_FRAME_DEADLINE: Duration = Duration::from_secs(4);
const MAX_CAMERA_DEVICES: usize = 16;
const MAX_CAMERA_ID_BYTES: usize = 256;
const CAMERA_SOURCE_ID: &str = "camera:primary";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    /// Portal node ID used only for this live portal session.
    pub source_id: String,
    /// Receipt timestamp in the shared process monotonic clock domain.
    pub timestamp_ns: u64,
    pub width: u32,
    pub height: u32,
    pub row_stride: i32,
    pub pixel_format: String,
    pub pixels: Vec<u8>,
    /// Number of frames dropped for this source since the preceding delivery.
    pub dropped_before: u64,
}

/// A camera exposed by the permission-scoped PipeWire remote. `id` is the
/// PipeWire node name and is only used locally to reselect the source after
/// opening the portal remote for recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDevice {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoEvent {
    Topology {
        streams: Vec<PortalStream>,
    },
    SourceStarted {
        source_id: String,
        timestamp_ns: u64,
    },
    SourceInterrupted {
        source_id: String,
        timestamp_ns: u64,
        reason: String,
    },
    SourceRecovered {
        source_id: String,
        timestamp_ns: u64,
    },
    Frame(VideoFrame),
    SourceUnavailable {
        source_id: String,
        reason: String,
    },
    WorkerStopped {
        reason: String,
    },
}

/// Owns the stream worker and its bounded frame receiver. Dropping the handle
/// asks PipeWire to stop and joins the worker, which releases the portal FD.
pub struct VideoCapture {
    receiver: Receiver<VideoEvent>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl VideoCapture {
    pub fn start(
        remote: OwnedFd,
        streams: Vec<PortalStream>,
        clock: SessionClock,
    ) -> Result<Self, CaptureError> {
        Self::start_with_capacity(remote, streams, clock, DEFAULT_FRAME_QUEUE)
    }

    pub fn start_with_capacity(
        remote: OwnedFd,
        streams: Vec<PortalStream>,
        clock: SessionClock,
        frame_queue_capacity: usize,
    ) -> Result<Self, CaptureError> {
        if streams.is_empty() {
            return Err(CaptureError::SourceUnavailable(
                "the screen-cast portal selected no display streams".into(),
            ));
        }
        if frame_queue_capacity == 0 {
            return Err(CaptureError::Unsupported(
                "video frame queue capacity must be at least one".into(),
            ));
        }

        Self::start_target(
            remote,
            PipeWireTarget::Displays(streams),
            clock,
            frame_queue_capacity,
        )
    }

    /// Enumerate only camera nodes visible through the caller's permission-
    /// scoped camera portal remote. This does not inspect the default PipeWire
    /// server and does not return globally visible devices.
    pub fn enumerate_camera_devices(remote: OwnedFd) -> Result<Vec<CameraDevice>, CaptureError> {
        pw::init();
        let loop_ =
            unsafe { pw::thread_loop::ThreadLoopBox::new(Some("proctoring-camera-list"), None) }
                .map_err(|error| CaptureError::Backend(error.to_string()))?;
        let context = pw::context::ContextBox::new(loop_.loop_(), None)
            .map_err(|error| CaptureError::Backend(error.to_string()))?;
        let core = context
            .connect_fd(remote, None)
            .map_err(|error| CaptureError::Backend(error.to_string()))?;
        let devices = collect_camera_globals(&loop_, &core)
            .map_err(|error| CaptureError::Backend(error.to_string()))?;
        if devices.len() > MAX_CAMERA_DEVICES {
            return Err(CaptureError::Unsupported(format!(
                "More than {MAX_CAMERA_DEVICES} cameras are available."
            )));
        }
        Ok(devices.into_iter().map(|(_, device)| device).collect())
    }

    /// Start one selected camera node from a permission-scoped camera portal
    /// remote. The node is looked up again by its local stable name so stale
    /// PipeWire numeric IDs are never reused across portal sessions.
    pub fn start_camera(
        remote: OwnedFd,
        camera_id: String,
        clock: SessionClock,
    ) -> Result<Self, CaptureError> {
        if camera_id.trim().is_empty() || camera_id.len() > MAX_CAMERA_ID_BYTES {
            return Err(CaptureError::Unsupported(
                "selected camera ID is invalid".into(),
            ));
        }
        Self::start_target(
            remote,
            PipeWireTarget::Cameras {
                sources: vec![(camera_id, CAMERA_SOURCE_ID.to_owned())],
                require_all: false,
            },
            clock,
            CAMERA_FRAME_QUEUE,
        )
    }

    pub fn start_all_cameras(
        remote: OwnedFd,
        sources: Vec<(String, String)>,
        clock: SessionClock,
    ) -> Result<Self, CaptureError> {
        if sources.is_empty() || sources.len() > MAX_CAMERA_DEVICES {
            return Err(CaptureError::Unsupported(format!(
                "Capture requires between 1 and {MAX_CAMERA_DEVICES} portal cameras."
            )));
        }
        Self::start_target(
            remote,
            PipeWireTarget::Cameras {
                sources,
                require_all: true,
            },
            clock,
            CAMERA_FRAME_QUEUE.max(MAX_CAMERA_DEVICES),
        )
    }

    fn start_target(
        remote: OwnedFd,
        target: PipeWireTarget,
        clock: SessionClock,
        frame_queue_capacity: usize,
    ) -> Result<Self, CaptureError> {
        if frame_queue_capacity == 0 {
            return Err(CaptureError::Unsupported(
                "video frame queue capacity must be at least one".into(),
            ));
        }

        let (events_tx, receiver) = bounded(frame_queue_capacity);
        let (stop, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("proctoring-pipewire-video-control".into())
            .spawn(move || {
                let result = run_pipewire(
                    remote,
                    target,
                    clock,
                    events_tx.clone(),
                    stop_rx,
                    ready_tx.clone(),
                );
                if let Err(error) = result {
                    let _ = events_tx.try_send(VideoEvent::WorkerStopped {
                        reason: error.to_string(),
                    });
                    let _ = ready_tx.try_send(Err(error.to_string()));
                }
            })
            .map_err(|error| {
                CaptureError::Backend(format!("could not start PipeWire worker: {error}"))
            })?;

        match ready_rx.recv_timeout(
            CAMERA_DISCOVERY_DEADLINE + CAMERA_FRAME_DEADLINE + Duration::from_secs(1),
        ) {
            Ok(Ok(())) => Ok(Self {
                receiver,
                stop: Some(stop),
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(CaptureError::Backend(error))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = stop.send(());
                let _ = worker.join();
                Err(CaptureError::Backend(
                    "PipeWire stream setup timed out".into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(CaptureError::Backend(
                    "PipeWire worker exited before stream setup completed".into(),
                ))
            }
        }
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<VideoEvent, crossbeam_channel::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    /// Stop capture explicitly. This call waits for the PipeWire worker to
    /// release all streams and the portal remote before returning.
    pub fn stop(mut self) {
        self.stop_worker();
    }

    /// Stop and join PipeWire first, then synchronously pass every event still
    /// in the bounded receiver to `consume`. This closes the producer before
    /// the consumer declares its final coverage ranges.
    pub fn stop_and_drain<F>(mut self, mut consume: F)
    where
        F: FnMut(VideoEvent),
    {
        self.stop_worker();
        for event in self.receiver.try_iter() {
            consume(event);
        }
    }

    fn stop_worker(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for VideoCapture {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

#[derive(Debug, Error)]
enum WorkerError {
    #[error("PipeWire initialization failed: {0}")]
    PipeWire(#[from] pw::Error),
    #[error("PipeWire could not create the remote context")]
    Context,
    #[error("PipeWire could not connect to the portal remote")]
    Core,
    #[error("PipeWire camera registry could not be read")]
    Registry,
    #[error("camera portal did not return its device registry before the deadline")]
    DiscoveryTimeout,
    #[error("selected camera is not present in the permission-scoped portal")]
    CameraUnavailable,
    #[error("The available cameras changed. Refresh devices and try again.")]
    CameraRosterChanged,
    #[error("PipeWire stream {source_id} failed: {reason}")]
    Stream { source_id: String, reason: String },
}

#[derive(Clone)]
struct CallbackState {
    source_id: String,
    clock: SessionClock,
    sender: Sender<VideoEvent>,
    dropped: Arc<AtomicU64>,
    received_frame: Arc<AtomicBool>,
    width: u32,
    height: u32,
    pixel_format: String,
    format_ready: bool,
}

#[derive(Clone)]
enum PipeWireTarget {
    Displays(Vec<PortalStream>),
    Cameras {
        sources: Vec<(String, String)>,
        require_all: bool,
    },
}

fn record_camera_global(
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
    cameras: &Mutex<Vec<(u32, CameraDevice)>>,
) {
    let Some(props) = global.props else { return };
    let device = camera_device_from_properties(
        global.type_ == ObjectType::Node,
        props.get("media.class"),
        props.get("node.name"),
        props.get("node.description"),
    );
    let Some(device) = device else { return };
    if let Ok(mut devices) = cameras.lock() {
        insert_camera_device(&mut devices, global.id, device);
    }
}

fn camera_device_from_properties(
    is_node: bool,
    media_class: Option<&str>,
    node_name: Option<&str>,
    description: Option<&str>,
) -> Option<CameraDevice> {
    if !is_node || media_class != Some("Video/Source") {
        return None;
    }
    let id = node_name?.trim();
    if id.is_empty() || id.len() > MAX_CAMERA_ID_BYTES {
        return None;
    }
    let label = description
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .unwrap_or(id);
    Some(CameraDevice {
        id: id.to_owned(),
        label: label.to_owned(),
    })
}

fn insert_camera_device(
    devices: &mut Vec<(u32, CameraDevice)>,
    node_id: u32,
    device: CameraDevice,
) {
    if devices.len() <= MAX_CAMERA_DEVICES && !devices.iter().any(|(_, item)| item.id == device.id)
    {
        devices.push((node_id, device));
    }
}

fn collect_camera_globals(
    loop_: &pw::thread_loop::ThreadLoopBox,
    core: &pw::core::CoreBox,
) -> Result<Vec<(u32, CameraDevice)>, WorkerError> {
    let registry = core.get_registry().map_err(|_| WorkerError::Registry)?;
    let cameras = Arc::new(Mutex::new(Vec::new()));
    let callback_cameras = Arc::clone(&cameras);
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| record_camera_global(global, &callback_cameras))
        .register();
    let sequence = core.sync(0).map_err(|_| WorkerError::Registry)?;
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let _core_listener = core
        .add_listener_local()
        .done(move |_, seq| {
            if seq == sequence {
                let _ = done_tx.try_send(());
            }
        })
        .register();
    loop_.start();
    let complete = done_rx.recv_timeout(CAMERA_DISCOVERY_DEADLINE).is_ok();
    loop_.stop();
    if !complete {
        return Err(WorkerError::DiscoveryTimeout);
    }
    let mut devices = cameras.lock().map_err(|_| WorkerError::Registry)?.clone();
    devices
        .sort_by(|(_, left), (_, right)| left.label.cmp(&right.label).then(left.id.cmp(&right.id)));
    Ok(devices)
}

fn run_pipewire(
    remote: OwnedFd,
    target: PipeWireTarget,
    clock: SessionClock,
    sender: Sender<VideoEvent>,
    stop: mpsc::Receiver<()>,
    ready: mpsc::SyncSender<Result<(), String>>,
) -> Result<(), WorkerError> {
    pw::init();
    // PipeWire's thread loop is used because the process callback may run on
    // its own thread while the control worker waits for stop/errors.
    let loop_ = unsafe { pw::thread_loop::ThreadLoopBox::new(Some("proctoring-capture"), None) }?;
    let context =
        pw::context::ContextBox::new(loop_.loop_(), None).map_err(|_| WorkerError::Context)?;
    let core = context
        .connect_fd(remote, None)
        .map_err(|_| WorkerError::Core)?;
    let is_camera = matches!(&target, PipeWireTarget::Cameras { .. });
    let wait_for_cameras = matches!(
        &target,
        PipeWireTarget::Cameras {
            require_all: true,
            ..
        }
    );
    let streams: Vec<(PortalStream, String, Option<CameraDevice>)> = match target {
        PipeWireTarget::Displays(streams) => streams
            .into_iter()
            .map(|stream| {
                let id = display_source_id(&stream);
                (stream, id, None)
            })
            .collect(),
        PipeWireTarget::Cameras {
            sources,
            require_all,
        } => {
            let cameras = collect_camera_globals(&loop_, &core)?;
            if require_all && cameras.len() != sources.len() {
                return Err(WorkerError::CameraRosterChanged);
            }
            let mut streams = Vec::new();
            for (name, source_id) in sources {
                let (node_id, camera) = cameras
                    .iter()
                    .find(|(_, camera)| camera.id == name)
                    .ok_or(WorkerError::CameraUnavailable)?;
                streams.push((
                    PortalStream {
                        pipewire_serial: None,
                        node_id: *node_id,
                        position: None,
                        size: None,
                    },
                    source_id,
                    Some(camera.clone()),
                ));
            }
            streams
        }
    };
    let mut pipewire_streams = Vec::with_capacity(streams.len());
    let mut listeners = Vec::with_capacity(streams.len());

    // Register all stream listeners before starting the graph thread.
    let mut camera_frames = Vec::new();
    for (source, source_id, camera) in &streams {
        let target = camera
            .as_ref()
            .map(|camera| camera.id.clone())
            .unwrap_or_else(|| source.node_id.to_string());
        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => if is_camera { "Camera" } else { "Screen" },
            *pw::keys::TARGET_OBJECT => target,
        };
        let stream = pw::stream::StreamBox::new(
            &core,
            if is_camera {
                "proctoring-portal-camera"
            } else {
                "proctoring-portal-screen"
            },
            props,
        )?;
        let received_frame = Arc::new(AtomicBool::new(false));
        if let Some(camera) = camera {
            camera_frames.push((&camera.label, received_frame.clone()));
        }
        let callback_state = CallbackState {
            source_id: source_id.clone(),
            clock: clock.clone(),
            sender: sender.clone(),
            dropped: Arc::new(AtomicU64::new(0)),
            received_frame,
            width: source.size.map_or(0, |(width, _)| width.max(0) as u32),
            height: source.size.map_or(0, |(_, height)| height.max(0) as u32),
            pixel_format: String::new(),
            format_ready: false,
        };
        let listener = stream
            .add_local_listener_with_user_data(callback_state)
            .state_changed(|_, state, old, new| {
                let timestamp_ns = state.clock.now_ns();
                let event = match (old, new) {
                    (_, pw::stream::StreamState::Error(reason)) => {
                        Some(VideoEvent::SourceUnavailable {
                            source_id: state.source_id.clone(),
                            reason,
                        })
                    }
                    (
                        pw::stream::StreamState::Unconnected | pw::stream::StreamState::Connecting,
                        pw::stream::StreamState::Streaming,
                    ) => Some(VideoEvent::SourceStarted {
                        source_id: state.source_id.clone(),
                        timestamp_ns,
                    }),
                    (pw::stream::StreamState::Paused, pw::stream::StreamState::Streaming) => {
                        Some(VideoEvent::SourceRecovered {
                            source_id: state.source_id.clone(),
                            timestamp_ns,
                        })
                    }
                    (pw::stream::StreamState::Streaming, pw::stream::StreamState::Paused) => {
                        Some(VideoEvent::SourceInterrupted {
                            source_id: state.source_id.clone(),
                            timestamp_ns,
                            reason: "PipeWire stream paused".into(),
                        })
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    if let Err(TrySendError::Full(_)) = state.sender.try_send(event) {
                        state.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .param_changed(|_, state, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else {
                    state.format_ready = false;
                    return;
                };
                let mut info = spa::param::video::VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    state.format_ready = false;
                    return;
                }
                let size = info.size();
                state.width = size.width;
                state.height = size.height;
                state.pixel_format = format!("{:?}", info.format());
                state.format_ready = state.width > 0 && state.height > 0;
            })
            .process(|stream, state| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                if !state.format_ready {
                    return;
                }
                let Some(data) = buffer.datas_mut().first_mut() else {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let chunk = data.chunk();
                let range = bounded_frame_range(chunk.offset(), chunk.size(), data_max_size(data));
                let row_stride = chunk.stride();
                let Some(payload) = data.data() else {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                let Some(range) = range.filter(|range| range.end <= payload.len()) else {
                    state.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                state.received_frame.store(true, Ordering::Release);
                let pixels = payload[range].to_vec();
                let frame = VideoFrame {
                    source_id: state.source_id.clone(),
                    timestamp_ns: state.clock.now_ns(),
                    width: state.width,
                    height: state.height,
                    row_stride,
                    pixel_format: state.pixel_format.clone(),
                    pixels,
                    dropped_before: state.dropped.swap(0, Ordering::Relaxed),
                };
                try_send_frame(&state.sender, &state.dropped, frame);
            })
            .register()?;

        let params_storage = format_params();
        let mut params =
            [Pod::from_bytes(&params_storage)
                .expect("serialized SPA format pod must remain valid")];
        let mut flags = pw::stream::StreamFlags::MAP_BUFFERS;
        if is_camera {
            flags |= pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::DONT_RECONNECT;
        }
        stream.connect(
            spa::utils::Direction::Input,
            Some(source.node_id),
            flags,
            &mut params,
        )?;
        pipewire_streams.push(stream);
        listeners.push(listener);
    }

    if !is_camera {
        let _ = sender.try_send(VideoEvent::Topology {
            streams: streams
                .iter()
                .map(|(stream, _, _)| stream.clone())
                .collect(),
        });
    }
    loop_.start();
    if wait_for_cameras {
        let deadline = Instant::now() + CAMERA_FRAME_DEADLINE;
        while let Some((label, _)) = camera_frames
            .iter()
            .find(|(_, received)| !received.load(Ordering::Acquire))
        {
            if Instant::now() >= deadline {
                loop_.stop();
                return Err(WorkerError::Stream { source_id: label.to_string(), reason: "Camera did not produce video. Check permissions and close any other app using it.".into() });
            }
            if !matches!(
                stop.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                loop_.stop();
                return Ok(());
            }
        }
    }
    let _ = ready.send(Ok(()));
    let _ = stop.recv();
    loop_.stop();
    drop(listeners);
    drop(pipewire_streams);
    drop(core);
    drop(context);
    Ok(())
}

fn data_max_size(data: &spa::buffer::Data) -> usize {
    data.as_raw().maxsize as usize
}

fn restore_dropped_frames(dropped: &AtomicU64, dropped_before: u64) {
    let count = dropped_before.saturating_add(1);
    // AtomicU64::update is unavailable on the desktop's minimum Rust version.
    let mut current = dropped.load(Ordering::Relaxed);
    while let Err(observed) = dropped.compare_exchange_weak(
        current,
        current.saturating_add(count),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        current = observed;
    }
}

fn try_send_frame(sender: &Sender<VideoEvent>, dropped: &AtomicU64, frame: VideoFrame) {
    if let Err(TrySendError::Full(VideoEvent::Frame(frame))) =
        sender.try_send(VideoEvent::Frame(frame))
    {
        // `frame.dropped_before` was removed from the atomic when this frame
        // was assembled. If the bounded queue rejects it, restore those prior
        // losses as well as this frame so the next delivery reports the gap.
        restore_dropped_frames(dropped, frame.dropped_before);
    }
}

fn display_source_id(source: &PortalStream) -> String {
    source.pipewire_serial.map_or_else(
        || format!("display-node:{}", source.node_id),
        |serial| format!("display:{serial}"),
    )
}

fn bounded_frame_range(offset: u32, size: u32, max_size: usize) -> Option<Range<usize>> {
    let start = usize::try_from(offset).ok()?;
    let size = usize::try_from(size).ok()?;
    if size == 0 || size > MAX_FRAME_BYTES {
        return None;
    }
    let end = start.checked_add(size)?;
    (end <= max_size).then_some(start..end)
}

fn format_params() -> Vec<u8> {
    use spa::{
        param::format::{FormatProperties, MediaSubtype, MediaType},
        pod::{Object, Property, Value, serialize::PodSerializer},
        utils::{Id, SpaTypes},
    };
    let object = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                Value::Id(Id(MediaType::Video.as_raw())),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(Id(MediaSubtype::Raw.as_raw())),
            ),
            Property::new(
                FormatProperties::VideoFormat.as_raw(),
                Value::Id(Id(spa::param::video::VideoFormat::BGRA.as_raw())),
            ),
        ],
    };
    let bytes = PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .expect("static SPA format pod must serialize")
    .0
    .into_inner();
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_registry_filter_accepts_only_named_video_sources() {
        let camera = camera_device_from_properties(
            true,
            Some("Video/Source"),
            Some("camera.usb-1"),
            Some("  USB Camera  "),
        );
        assert_eq!(
            camera,
            Some(CameraDevice {
                id: "camera.usb-1".into(),
                label: "USB Camera".into(),
            })
        );

        assert!(
            camera_device_from_properties(false, Some("Video/Source"), Some("camera.usb-1"), None,)
                .is_none()
        );
        assert!(
            camera_device_from_properties(true, Some("Audio/Source"), Some("camera.usb-1"), None,)
                .is_none()
        );
        assert!(
            camera_device_from_properties(true, Some("Video/Source"), Some("  "), None).is_none()
        );
        assert!(
            camera_device_from_properties(
                true,
                Some("Video/Source"),
                Some(&"x".repeat(MAX_CAMERA_ID_BYTES + 1)),
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn camera_registry_retains_overflow_to_report_it() {
        let mut devices = Vec::new();
        let first = CameraDevice {
            id: "camera-0".into(),
            label: "Camera 0".into(),
        };
        insert_camera_device(&mut devices, 1, first.clone());
        insert_camera_device(&mut devices, 2, first);
        for index in 1..=MAX_CAMERA_DEVICES {
            insert_camera_device(
                &mut devices,
                index as u32 + 2,
                CameraDevice {
                    id: format!("camera-{index}"),
                    label: format!("Camera {index}"),
                },
            );
        }
        assert_eq!(devices.len(), MAX_CAMERA_DEVICES + 1);
        assert_eq!(devices[0].0, 1);
        assert_eq!(devices[0].1.id, "camera-0");
    }

    #[test]
    fn frame_slice_is_bounded_to_pipewire_data_and_maximum() {
        assert_eq!(bounded_frame_range(4, 8, 12), Some(4..12));
        assert_eq!(bounded_frame_range(5, 8, 12), None);
        assert_eq!(bounded_frame_range(0, 0, 12), None);
        assert_eq!(
            bounded_frame_range(0, (MAX_FRAME_BYTES + 1) as u32, usize::MAX),
            None
        );
    }

    #[test]
    fn rejected_frame_restores_prior_drops_and_counts_itself() {
        let (sender, receiver) = bounded(1);
        sender
            .try_send(VideoEvent::Topology { streams: vec![] })
            .unwrap();
        let dropped = AtomicU64::new(3);
        let frame = test_frame(dropped.swap(0, Ordering::Relaxed));
        try_send_frame(&sender, &dropped, frame);
        assert_eq!(dropped.load(Ordering::Relaxed), 4);

        let _ = receiver.try_recv().unwrap();
        let next = test_frame(dropped.swap(0, Ordering::Relaxed));
        try_send_frame(&sender, &dropped, next);
        let VideoEvent::Frame(delivered) = receiver.try_recv().unwrap() else {
            panic!("expected the recovered frame")
        };
        assert_eq!(delivered.dropped_before, 4);
    }

    #[test]
    fn dropped_frame_count_saturates_instead_of_wrapping() {
        let dropped = AtomicU64::new(u64::MAX - 1);
        restore_dropped_frames(&dropped, 1);
        assert_eq!(dropped.load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn rejected_frame_preserves_drops_since_it_was_assembled() {
        let dropped = AtomicU64::new(2);
        restore_dropped_frames(&dropped, 3);
        assert_eq!(dropped.load(Ordering::Relaxed), 6);
    }

    fn test_frame(dropped_before: u64) -> VideoFrame {
        VideoFrame {
            source_id: "display:test".into(),
            timestamp_ns: 1,
            width: 1,
            height: 1,
            row_stride: 4,
            pixel_format: "BGRA".into(),
            pixels: vec![0; 4],
            dropped_before,
        }
    }

    #[test]
    fn stable_pipewire_serial_is_preferred_for_display_identity() {
        assert_eq!(
            display_source_id(&PortalStream {
                pipewire_serial: Some(91),
                node_id: 7,
                position: None,
                size: None,
            }),
            "display:91"
        );
        assert_eq!(
            display_source_id(&PortalStream {
                pipewire_serial: None,
                node_id: 7,
                position: None,
                size: None,
            }),
            "display-node:7"
        );
    }

    #[test]
    fn zero_capacity_is_rejected_before_pipewire_setup() {
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let result = VideoCapture::start_with_capacity(
            fd,
            vec![PortalStream {
                pipewire_serial: Some(10),
                node_id: 20,
                position: Some((0, 0)),
                size: Some((1920, 1080)),
            }],
            SessionClock::start(),
            0,
        );
        assert!(matches!(result, Err(CaptureError::Unsupported(_))));
    }
}
