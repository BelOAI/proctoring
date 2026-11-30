//! Bounded X11 display capture for Xorg sessions.
//!
//! X11 has no desktop capture permission portal equivalent. Access is granted
//! by the user's X server credentials. This backend enumerates active RandR
//! monitors and captures only monitors explicitly selected by the caller.
//! Frames are converted to packed RGBA on the capture worker and passed into
//! the same bounded event queue used by the Wayland backend.

use crate::{CaptureError, PortalStream, SessionClock};
use crossbeam_channel::{
    Receiver, RecvTimeoutError as ChannelRecvTimeoutError, Sender, TrySendError, bounded,
};
use std::{
    collections::{HashMap, HashSet},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thiserror::Error;
use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as RandrConnectionExt,
        xproto::{ConnectionExt as XprotoConnectionExt, ImageFormat},
    },
    rust_connection::RustConnection,
};

use crate::video::{VideoEvent, VideoFrame};

const DEFAULT_FRAME_QUEUE: usize = 3;
const MAX_MONITORS: usize = 16;
const MAX_DIMENSION: u32 = 8192;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const FRAME_INTERVAL: Duration = Duration::from_millis(67);
const STOP_POLL: Duration = Duration::from_millis(25);
const RECONNECT_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11Display {
    /// Stable RandR monitor name, e.g. `DP-1` or `eDP-1`.
    pub id: String,
    pub label: String,
    pub position: (i32, i32),
    pub size: (u32, u32),
}

#[derive(Debug, Error)]
pub enum X11Error {
    #[error("could not connect to the X11 display: {0}")]
    Connection(String),
    #[error("X11 RandR monitor enumeration failed: {0}")]
    Enumeration(String),
    #[error("selected X11 monitor is not available: {0}")]
    DisplayNotFound(String),
    #[error("X11 display pixel format is unsupported: {0}")]
    PixelFormat(String),
    #[error("X11 frame size exceeds capture limits")]
    FrameTooLarge,
}

#[derive(Clone, Copy, Debug)]
struct PixelLayout {
    bytes_per_pixel: usize,
    row_stride: usize,
    little_endian: bool,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
}

pub fn enumerate_displays() -> Result<Vec<X11Display>, X11Error> {
    let (connection, screen_number) =
        x11rb::connect(None).map_err(|error| X11Error::Connection(error.to_string()))?;
    let screen = &connection.setup().roots[screen_number];
    let version = connection
        .randr_query_version(1, 5)
        .map_err(|error| X11Error::Enumeration(error.to_string()))?
        .reply()
        .map_err(|error| X11Error::Enumeration(error.to_string()))?;
    if (version.major_version, version.minor_version) < (1, 5) {
        return Err(X11Error::Enumeration(
            "RandR 1.5 monitor enumeration is required".into(),
        ));
    }
    let response = connection
        .randr_get_monitors(screen.root, true)
        .map_err(|error| X11Error::Enumeration(error.to_string()))?
        .reply()
        .map_err(|error| X11Error::Enumeration(error.to_string()))?;
    if response.monitors.len() > MAX_MONITORS {
        return Err(X11Error::Enumeration(format!(
            "X11 reports {} monitors; the supported bound is {MAX_MONITORS}",
            response.monitors.len()
        )));
    }
    let mut monitors = Vec::with_capacity(response.monitors.len());
    for monitor in response.monitors {
        if monitor.width == 0 || monitor.height == 0 {
            continue;
        }
        let name = connection
            .get_atom_name(monitor.name)
            .map_err(|error| X11Error::Enumeration(error.to_string()))?
            .reply()
            .map_err(|error| X11Error::Enumeration(error.to_string()))?
            .name;
        let id = String::from_utf8_lossy(&name).trim().to_owned();
        if id.is_empty() {
            continue;
        }
        monitors.push(X11Display {
            label: id.clone(),
            id,
            position: (i32::from(monitor.x), i32::from(monitor.y)),
            size: (u32::from(monitor.width), u32::from(monitor.height)),
        });
    }
    if monitors.is_empty() {
        return Err(X11Error::Enumeration(
            "X11 returned no active RandR monitors".into(),
        ));
    }
    Ok(monitors)
}

/// X11 monitor selection retained while recording, analogous to the live
/// ScreenCast portal session on Wayland.
pub struct X11DisplaySession {
    displays: Vec<X11Display>,
    select_all: bool,
}

impl X11DisplaySession {
    pub fn request_monitors(selected_ids: &[String]) -> Result<Self, X11Error> {
        if selected_ids.len() > MAX_MONITORS {
            return Err(X11Error::Enumeration(format!(
                "select at most {MAX_MONITORS} X11 monitors"
            )));
        }
        let available = enumerate_displays()?;
        let select_all = selected_ids.is_empty();
        let displays = if select_all {
            available
        } else {
            let mut displays = Vec::with_capacity(selected_ids.len());
            for id in selected_ids {
                let display = available
                    .iter()
                    .find(|display| display.id == *id)
                    .cloned()
                    .ok_or_else(|| X11Error::DisplayNotFound(id.clone()))?;
                if displays
                    .iter()
                    .any(|selected: &X11Display| selected.id == display.id)
                {
                    return Err(X11Error::Enumeration(
                        "selected X11 monitor IDs must be unique".into(),
                    ));
                }
                displays.push(display);
            }
            displays
        };
        for display in &displays {
            validate_dimensions(display.size.0, display.size.1)?;
        }
        if displays.is_empty() {
            return Err(X11Error::Enumeration(
                "no X11 monitors were selected".into(),
            ));
        }
        Ok(Self {
            displays,
            select_all,
        })
    }

    pub fn displays(&self) -> &[X11Display] {
        &self.displays
    }

    pub fn streams(&self) -> Vec<PortalStream> {
        self.displays
            .iter()
            .enumerate()
            .map(|(index, display)| PortalStream {
                pipewire_serial: Some(x11_source_serial(&display.id)),
                node_id: index as u32,
                position: Some(display.position),
                size: Some((display.size.0 as i32, display.size.1 as i32)),
            })
            .collect()
    }

    pub fn start_video_capture(
        &self,
        clock: SessionClock,
    ) -> Result<X11VideoCapture, CaptureError> {
        X11VideoCapture::start_with_selection(self.displays.clone(), self.select_all, clock)
    }
}

/// Owns the X11 polling worker and a bounded queue of captured frames.
pub struct X11VideoCapture {
    receiver: Receiver<VideoEvent>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl X11VideoCapture {
    pub fn start(displays: Vec<X11Display>, clock: SessionClock) -> Result<Self, CaptureError> {
        Self::start_with_selection(displays, false, clock)
    }

    pub fn start_with_capacity(
        displays: Vec<X11Display>,
        clock: SessionClock,
        queue_capacity: usize,
    ) -> Result<Self, CaptureError> {
        Self::start_with_selection_and_capacity(displays, false, clock, queue_capacity)
    }

    fn start_with_selection(
        displays: Vec<X11Display>,
        select_all: bool,
        clock: SessionClock,
    ) -> Result<Self, CaptureError> {
        Self::start_with_selection_and_capacity(displays, select_all, clock, DEFAULT_FRAME_QUEUE)
    }

    fn start_with_selection_and_capacity(
        displays: Vec<X11Display>,
        select_all: bool,
        clock: SessionClock,
        queue_capacity: usize,
    ) -> Result<Self, CaptureError> {
        if displays.is_empty() || displays.len() > MAX_MONITORS {
            return Err(CaptureError::SourceUnavailable(
                "no X11 monitor was selected".into(),
            ));
        }
        if queue_capacity == 0 {
            return Err(CaptureError::Unsupported(
                "video frame queue capacity must be at least one".into(),
            ));
        }
        for display in &displays {
            validate_dimensions(display.size.0, display.size.1)
                .map_err(|error| CaptureError::Unsupported(error.to_string()))?;
        }
        let (events_tx, receiver) = bounded(queue_capacity);
        let (stop, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("proctoring-x11-video".into())
            .spawn(move || run_capture(displays, select_all, clock, events_tx, stop_rx, ready_tx))
            .map_err(|error| {
                CaptureError::Backend(format!("could not start X11 capture: {error}"))
            })?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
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
                    "X11 display connection did not finish within five seconds".into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(CaptureError::Backend(
                    "X11 capture worker exited before startup completed".into(),
                ))
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<VideoEvent, ChannelRecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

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

impl Drop for X11VideoCapture {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

#[derive(Default)]
struct TopologyDiff {
    current: Vec<X11Display>,
    changed: Vec<X11Display>,
    removed: Vec<X11Display>,
    added: Vec<X11Display>,
}

fn diff_topology(
    selected_ids: &[String],
    previous: &[X11Display],
    available: &[X11Display],
) -> TopologyDiff {
    let previous_by_id = previous
        .iter()
        .map(|display| (display.id.as_str(), display))
        .collect::<HashMap<_, _>>();
    let available_by_id = available
        .iter()
        .map(|display| (display.id.as_str(), display))
        .collect::<HashMap<_, _>>();
    let current = selected_ids
        .iter()
        .filter_map(|id| {
            available_by_id
                .get(id.as_str())
                .map(|display| (*display).clone())
        })
        .collect::<Vec<_>>();
    let current_ids = current
        .iter()
        .map(|display| display.id.clone())
        .collect::<HashSet<_>>();
    let mut diff = TopologyDiff {
        current,
        ..TopologyDiff::default()
    };
    for display in previous {
        if !current_ids.contains(&display.id) {
            diff.removed.push(display.clone());
        }
    }
    for display in &diff.current {
        match previous_by_id.get(display.id.as_str()) {
            Some(previous) if **previous != *display => diff.changed.push(display.clone()),
            None => diff.added.push(display.clone()),
            _ => {}
        }
    }
    diff
}

fn run_capture(
    displays: Vec<X11Display>,
    select_all: bool,
    clock: SessionClock,
    sender: Sender<VideoEvent>,
    stop: mpsc::Receiver<()>,
    ready: mpsc::SyncSender<Result<(), String>>,
) {
    let (connection, screen_number, layouts) = match connect_capture(&displays) {
        Ok(value) => value,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let streams = stream_metadata(&displays);
    let _ = sender.try_send(VideoEvent::Topology { streams });
    let _ = ready.send(Ok(()));

    let mut connection = Some((connection, screen_number, layouts));
    let mut active_displays = displays;
    let selected_ids = if select_all {
        Vec::new()
    } else {
        active_displays
            .iter()
            .map(|display| display.id.clone())
            .collect::<Vec<_>>()
    };
    let mut last_frame = Instant::now();
    let mut last_topology_check = Instant::now();
    let mut dropped = HashMap::<String, u64>::new();
    let mut interrupted = HashSet::<String>::new();
    let mut unavailable = HashSet::<String>::new();
    loop {
        if stop.try_recv().is_ok() {
            break;
        }
        if last_topology_check.elapsed() >= Duration::from_secs(1) {
            last_topology_check = Instant::now();
            if let Ok(available) = enumerate_displays() {
                let current_selection = if select_all {
                    available
                        .iter()
                        .map(|display| display.id.clone())
                        .collect::<Vec<_>>()
                } else {
                    selected_ids.clone()
                };
                let diff = diff_topology(&current_selection, &active_displays, &available);
                let changed =
                    !diff.changed.is_empty() || !diff.removed.is_empty() || !diff.added.is_empty();
                if changed {
                    let now = clock.now_ns();
                    for display in &diff.changed {
                        let _ = sender.try_send(VideoEvent::SourceInterrupted {
                            source_id: display_source_id(display),
                            timestamp_ns: now,
                            reason:
                                "RandR monitor position or size changed; rebuilding capture stream"
                                    .into(),
                        });
                        interrupted.insert(display.id.clone());
                    }
                    for display in &diff.removed {
                        let _ = sender.try_send(VideoEvent::SourceUnavailable {
                            source_id: display_source_id(display),
                            reason: "RandR monitor was removed or is no longer available".into(),
                        });
                        unavailable.insert(display.id.clone());
                        interrupted.remove(&display.id);
                    }
                    for display in &diff.added {
                        if unavailable.remove(&display.id) {
                            let _ = sender.try_send(VideoEvent::SourceRecovered {
                                source_id: display_source_id(display),
                                timestamp_ns: now,
                            });
                        } else {
                            let _ = sender.try_send(VideoEvent::SourceStarted {
                                source_id: display_source_id(display),
                                timestamp_ns: now,
                            });
                        }
                    }
                    active_displays = diff.current;
                    let _ = sender.try_send(VideoEvent::Topology {
                        streams: stream_metadata(&active_displays),
                    });
                    connection = None;
                }
            }
        }
        if last_frame.elapsed() < FRAME_INTERVAL {
            thread::sleep(STOP_POLL);
            continue;
        }
        last_frame = Instant::now();
        if connection.is_none() && !active_displays.is_empty() {
            match connect_capture(&active_displays) {
                Ok(restored) => {
                    for display in &active_displays {
                        if interrupted.remove(&display.id) {
                            let _ = sender.try_send(VideoEvent::SourceRecovered {
                                source_id: display_source_id(display),
                                timestamp_ns: clock.now_ns(),
                            });
                        }
                    }
                    connection = Some(restored);
                }
                Err(_) => {
                    for display in &active_displays {
                        if interrupted.insert(display.id.clone()) {
                            let _ = sender.try_send(VideoEvent::SourceInterrupted {
                                source_id: display_source_id(display),
                                timestamp_ns: clock.now_ns(),
                                reason: "X11 display connection is unavailable; retrying".into(),
                            });
                        }
                    }
                    thread::sleep(RECONNECT_DELAY);
                    continue;
                }
            }
        }
        let Some((conn, screen_number, layouts)) = connection.as_ref() else {
            if active_displays.is_empty() {
                thread::sleep(RECONNECT_DELAY);
            }
            continue;
        };
        let screen = &conn.setup().roots[*screen_number];
        for (index, display) in active_displays.iter().enumerate() {
            let dropped_before = dropped.remove(&display.id).unwrap_or_default();
            match capture_monitor(
                conn,
                screen.root,
                display,
                &layouts[index],
                &clock,
                dropped_before,
            ) {
                Ok(frame) => {
                    if interrupted.remove(&display.id) {
                        let _ = sender.try_send(VideoEvent::SourceRecovered {
                            source_id: frame.source_id.clone(),
                            timestamp_ns: frame.timestamp_ns,
                        });
                    }
                    if let Err(TrySendError::Full(_)) = sender.try_send(VideoEvent::Frame(frame)) {
                        *dropped.entry(display.id.clone()).or_default() += 1;
                    }
                }
                Err(error) => {
                    connection = None;
                    if interrupted.insert(display.id.clone()) {
                        let _ = sender.try_send(VideoEvent::SourceInterrupted {
                            source_id: display_source_id(display),
                            timestamp_ns: clock.now_ns(),
                            reason: error.to_string(),
                        });
                    }
                    *dropped.entry(display.id.clone()).or_default() += 1;
                    break;
                }
            }
        }
    }
}

fn connect_capture(
    displays: &[X11Display],
) -> Result<(RustConnection, usize, Vec<PixelLayout>), X11Error> {
    let (connection, screen_number) =
        x11rb::connect(None).map_err(|error| X11Error::Connection(error.to_string()))?;
    let screen = &connection.setup().roots[screen_number];
    let depth = screen.root_depth;
    let pixmap = connection
        .setup()
        .pixmap_formats
        .iter()
        .find(|format| format.depth == depth)
        .ok_or_else(|| X11Error::PixelFormat(format!("missing format for depth {depth}")))?;
    let visual = screen
        .allowed_depths
        .iter()
        .find(|allowed| allowed.depth == depth)
        .and_then(|allowed| {
            allowed
                .visuals
                .iter()
                .find(|visual| visual.visual_id == screen.root_visual)
        })
        .ok_or_else(|| X11Error::PixelFormat("root visual was not found".into()))?;
    let order = connection.setup().image_byte_order;
    let little_endian = matches!(order, x11rb::protocol::xproto::ImageOrder::LSB_FIRST);
    let mut layouts = Vec::with_capacity(displays.len());
    for display in displays {
        let (width, height) = display.size;
        validate_dimensions(width, height)?;
        let bytes_per_pixel = usize::from(pixmap.bits_per_pixel).div_ceil(8);
        let pad = usize::from(pixmap.scanline_pad).max(8);
        let row_stride =
            ((width as usize * usize::from(pixmap.bits_per_pixel)).div_ceil(pad) * pad) / 8;
        if !(3..=4).contains(&bytes_per_pixel) || row_stride > MAX_FRAME_BYTES {
            return Err(X11Error::PixelFormat(format!(
                "{} bits per pixel with {}-bit scanline padding",
                pixmap.bits_per_pixel, pixmap.scanline_pad
            )));
        }
        layouts.push(PixelLayout {
            bytes_per_pixel,
            row_stride,
            little_endian,
            red_mask: visual.red_mask,
            green_mask: visual.green_mask,
            blue_mask: visual.blue_mask,
        });
    }
    Ok((connection, screen_number, layouts))
}

fn capture_monitor(
    connection: &RustConnection,
    root: u32,
    display: &X11Display,
    layout: &PixelLayout,
    clock: &SessionClock,
    dropped_before: u64,
) -> Result<VideoFrame, X11Error> {
    let (width, height) = display.size;
    let rgba_stride = (width as usize)
        .checked_mul(4)
        .ok_or(X11Error::FrameTooLarge)?;
    let rgba_size = rgba_stride
        .checked_mul(height as usize)
        .ok_or(X11Error::FrameTooLarge)?;
    let raw_size = layout
        .row_stride
        .checked_mul(height as usize)
        .ok_or(X11Error::FrameTooLarge)?;
    if rgba_size > MAX_FRAME_BYTES || raw_size > MAX_FRAME_BYTES {
        return Err(X11Error::FrameTooLarge);
    }
    let x = i16::try_from(display.position.0).map_err(|_| X11Error::FrameTooLarge)?;
    let y = i16::try_from(display.position.1).map_err(|_| X11Error::FrameTooLarge)?;
    let reply = connection
        .get_image(
            ImageFormat::Z_PIXMAP,
            root,
            x,
            y,
            width as u16,
            height as u16,
            u32::MAX,
        )
        .map_err(|error| X11Error::Connection(error.to_string()))?
        .reply()
        .map_err(|error| X11Error::Connection(error.to_string()))?;
    if reply.data.len() < raw_size {
        return Err(X11Error::PixelFormat(
            "X11 returned a truncated image".into(),
        ));
    }
    let pixels = convert_to_rgba(&reply.data[..raw_size], width, height, *layout)?;
    Ok(VideoFrame {
        source_id: display_source_id(display),
        timestamp_ns: clock.now_ns(),
        width,
        height,
        row_stride: rgba_stride as i32,
        pixel_format: "RGBA".into(),
        pixels,
        dropped_before,
    })
}

fn convert_to_rgba(
    source: &[u8],
    width: u32,
    height: u32,
    layout: PixelLayout,
) -> Result<Vec<u8>, X11Error> {
    validate_dimensions(width, height)?;
    let output_size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(X11Error::FrameTooLarge)?;
    let required = layout
        .row_stride
        .checked_mul(height as usize)
        .ok_or(X11Error::FrameTooLarge)?;
    if output_size > MAX_FRAME_BYTES || required > MAX_FRAME_BYTES || source.len() < required {
        return Err(X11Error::FrameTooLarge);
    }
    let mut output = vec![0_u8; output_size];
    let mut dst = 0;
    for row in 0..height as usize {
        let row_start = row * layout.row_stride;
        for col in 0..width as usize {
            let start = row_start + col * layout.bytes_per_pixel;
            let bytes = &source[start..start + layout.bytes_per_pixel];
            let pixel = if layout.little_endian {
                bytes
                    .iter()
                    .enumerate()
                    .fold(0_u32, |value, (shift, byte)| {
                        value | (u32::from(*byte) << (shift * 8))
                    })
            } else {
                bytes
                    .iter()
                    .fold(0_u32, |value, byte| (value << 8) | u32::from(*byte))
            };
            output[dst] = expand_component(pixel, layout.red_mask)?;
            output[dst + 1] = expand_component(pixel, layout.green_mask)?;
            output[dst + 2] = expand_component(pixel, layout.blue_mask)?;
            output[dst + 3] = 255;
            dst += 4;
        }
    }
    Ok(output)
}

fn expand_component(pixel: u32, mask: u32) -> Result<u8, X11Error> {
    if mask == 0 {
        return Err(X11Error::PixelFormat("visual color mask is empty".into()));
    }
    let shift = mask.trailing_zeros();
    let component_mask = mask >> shift;
    let component = (pixel & mask) >> shift;
    Ok(((u64::from(component) * 255) / u64::from(component_mask)) as u8)
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), X11Error> {
    let size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(X11Error::FrameTooLarge)?;
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || size > MAX_FRAME_BYTES
    {
        return Err(X11Error::FrameTooLarge);
    }
    Ok(())
}

fn x11_source_serial(id: &str) -> u64 {
    id.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn stream_metadata(displays: &[X11Display]) -> Vec<PortalStream> {
    displays
        .iter()
        .enumerate()
        .map(|(index, display)| PortalStream {
            pipewire_serial: Some(x11_source_serial(&display.id)),
            node_id: index as u32,
            position: Some(display.position),
            size: Some((display.size.0 as i32, display.size.1 as i32)),
        })
        .collect()
}

fn display_source_id(display: &X11Display) -> String {
    format!("display:{}", x11_source_serial(&display.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(little_endian: bool) -> PixelLayout {
        PixelLayout {
            bytes_per_pixel: 4,
            row_stride: 8,
            little_endian,
            red_mask: 0x00ff0000,
            green_mask: 0x0000ff00,
            blue_mask: 0x000000ff,
        }
    }

    #[test]
    fn converts_x11_bgra_memory_to_tight_rgba() {
        let source = [0x33, 0x22, 0x11, 0xff, 0x66, 0x55, 0x44, 0xff];
        let rgba = convert_to_rgba(&source, 2, 1, layout(true)).unwrap();
        assert_eq!(rgba, [0x11, 0x22, 0x33, 255, 0x44, 0x55, 0x66, 255]);
    }

    #[test]
    fn respects_scanline_padding_and_big_endian_pixels() {
        let mut format = layout(false);
        format.row_stride = 12;
        let source = [
            0x00, 0x11, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66, 0xaa, 0xbb, 0xcc, 0xdd,
        ];
        let rgba = convert_to_rgba(&source, 2, 1, format).unwrap();
        assert_eq!(rgba, [0x11, 0x22, 0x33, 255, 0x44, 0x55, 0x66, 255]);
    }

    #[test]
    fn rejects_oversized_or_truncated_frames() {
        assert!(matches!(
            validate_dimensions(9000, 1),
            Err(X11Error::FrameTooLarge)
        ));
        assert!(convert_to_rgba(&[0; 7], 2, 1, layout(true)).is_err());
    }

    #[test]
    fn stable_source_ids_are_bound_to_monitor_name() {
        assert_ne!(x11_source_serial("DP-1"), x11_source_serial("HDMI-1"));
        assert_eq!(x11_source_serial("DP-1"), x11_source_serial("DP-1"));
    }

    #[test]
    fn topology_diff_detects_geometry_removal_and_addition() {
        let display = |id: &str, x, width| X11Display {
            id: id.into(),
            label: id.into(),
            position: (x, 0),
            size: (width, 1080),
        };
        let selected = vec!["DP-1".into(), "HDMI-1".into(), "USB-C".into()];
        let previous = vec![display("DP-1", 0, 1920), display("HDMI-1", 1920, 1920)];
        let available = vec![display("DP-1", 0, 2560), display("USB-C", 2560, 1920)];
        let diff = diff_topology(&selected, &previous, &available);
        assert_eq!(diff.current, available);
        assert_eq!(diff.changed, vec![display("DP-1", 0, 2560)]);
        assert_eq!(diff.removed, vec![display("HDMI-1", 1920, 1920)]);
        assert_eq!(diff.added, vec![display("USB-C", 2560, 1920)]);
    }
}
