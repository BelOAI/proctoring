//! Windows 10/11 capture proof of concept for the Proctoring Toolkit.
//!
//! Display pixels come from Windows Graphics Capture. System loopback and
//! microphone audio come from WASAPI. A selected camera is captured through
//! WinRT MediaCapture. This crate emits raw timestamped media packets only.
//! The Windows-specific Tauri adapter owns bounded Media Foundation encoding,
//! segment finalization, and SQLite receipts; the shared desktop engine owns
//! upload and server confirmation.

#![cfg(target_os = "windows")]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
mod camera;
pub use camera::{CameraDevice, enumerate_cameras};
mod fmp4_encoder;
pub(crate) mod fmp4_normalize;
pub use fmp4_encoder::{Fmp4Encoder, Fmp4EncoderError};
mod activity;
pub use activity::{
    ProcessBasenameSnapshot, WindowsActivityError, WindowsInputSampler,
    enumerate_process_basenames, evaluate_process_snapshot,
};

use thiserror::Error;
use wasapi::{AudioClient, Direction, SampleType, StreamMode, initialize_mta};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
};

/// Windows Media Foundation encoding primitives supplied by
/// `windows-capture`. Its input queues are patched to be bounded in the local
/// vendored fork; only the Windows recording worker feeds the encoders, so
/// back-pressure stays off UI and async-runtime threads.
pub use windows_capture::encoder::{
    AudioSettingsBuilder, AudioSettingsSubType, ContainerSettingsBuilder, VideoEncoder,
    VideoEncoderError, VideoSettingsBuilder, VideoSettingsSubType,
};

const QUEUE_CAPACITY: usize = 4;
const AUDIO_POLL_INTERVAL: Duration = Duration::from_millis(8);
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_AUDIO_PACKET_BYTES: usize = 4 * 1024 * 1024;
const LIVE_FRAME_QUEUE_CAPACITY: usize = 2;
const LIVE_AUDIO_QUEUE_CAPACITY: usize = 10;
const MAX_LIVE_AUDIO_PACKET_BYTES: usize = 256 * 1024;

/// One raw display frame sent only to an explicitly attached publisher.
/// Pixels remain inside Rust and are never exposed through Tauri IPC.
#[derive(Clone, Debug)]
pub struct LiveDisplayFrame {
    pub source_id: String,
    pub timestamp_ns: u64,
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub pixel_format: String,
    pub pixels: Vec<u8>,
    pub dropped_before: u64,
}

/// Timestamped copy of the selected microphone packet. It is allocated only
/// when an authorized live-audio receiver is attached.
#[derive(Clone, Debug)]
pub struct LiveAudioChunk {
    pub source: LiveAudioSource,
    pub timestamp_ns: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub sample_type: AudioSampleType,
    pub block_align: u32,
    pub samples: Vec<u8>,
    pub dropped_before: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveAudioSource {
    Microphone,
    SystemAudio,
}

impl LiveAudioSource {
    fn capture_source_id(self) -> &'static str {
        match self {
            Self::Microphone => "windows.wasapi.microphone.default-capture",
            Self::SystemAudio => "windows.wasapi.system-loopback.default-render",
        }
    }
}

#[derive(Default, Clone)]
pub struct LiveAudioTap(Arc<LiveAudioTapInner>);

#[derive(Default)]
struct LiveAudioTapInner {
    sender: Mutex<Option<(u64, Vec<LiveAudioSource>, SyncSender<LiveAudioChunk>)>>,
    generation: AtomicU64,
    dropped: AtomicU64,
    attached: AtomicBool,
}

pub struct LiveAudioReceiver {
    receiver: Receiver<LiveAudioChunk>,
    tap: LiveAudioTap,
    generation: u64,
}

impl LiveAudioTap {
    pub fn take_receiver(&self, sources: &[LiveAudioSource]) -> Result<LiveAudioReceiver, String> {
        if sources.is_empty()
            || sources
                .iter()
                .any(|source| sources.iter().filter(|item| *item == source).count() > 1)
        {
            return Err("Select one or more unique Windows live audio sources.".into());
        }
        let mut current = self
            .0
            .sender
            .lock()
            .map_err(|_| "Windows live audio tap is unavailable")?;
        if current.is_some() {
            return Err("A Windows live audio receiver is already attached.".into());
        }
        let (sender, receiver) = mpsc::sync_channel(LIVE_AUDIO_QUEUE_CAPACITY);
        let generation = self.0.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.0.dropped.store(0, Ordering::Release);
        *current = Some((generation, sources.to_vec(), sender));
        self.0.attached.store(true, Ordering::Release);
        Ok(LiveAudioReceiver {
            receiver,
            tap: self.clone(),
            generation,
        })
    }

    pub fn close(&self) {
        if let Ok(mut current) = self.0.sender.lock() {
            *current = None;
            self.0.attached.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn publish(&self, chunk: &CapturePacket) {
        self.publish_selected(chunk, Some(LiveAudioSource::Microphone.capture_source_id()));
    }

    fn publish_selected(&self, chunk: &CapturePacket, microphone: Option<&str>) {
        if !self.0.attached.load(Ordering::Acquire) {
            return;
        }
        let CapturePacket::AudioChunk {
            source_id,
            timestamp_ns,
            sample_rate,
            channels,
            bits_per_sample,
            sample_type,
            block_align,
            samples,
            dropped_before,
        } = chunk
        else {
            return;
        };
        let source = if Some(source_id.as_str()) == microphone {
            LiveAudioSource::Microphone
        } else if source_id == LiveAudioSource::SystemAudio.capture_source_id() {
            LiveAudioSource::SystemAudio
        } else {
            return;
        };
        if samples.len() > MAX_LIVE_AUDIO_PACKET_BYTES {
            self.0
                .dropped
                .fetch_add(dropped_before.saturating_add(1), Ordering::AcqRel);
            return;
        }
        let current = match self.0.sender.try_lock() {
            Ok(current) => current,
            Err(_) => {
                self.0
                    .dropped
                    .fetch_add(dropped_before.saturating_add(1), Ordering::AcqRel);
                return;
            }
        };
        let Some((_, selected_sources, sender)) = current.as_ref() else {
            return;
        };
        if !selected_sources.contains(&source) {
            return;
        }
        let chunk = LiveAudioChunk {
            source,
            timestamp_ns: *timestamp_ns,
            sample_rate: *sample_rate,
            channels: *channels,
            bits_per_sample: *bits_per_sample,
            sample_type: *sample_type,
            block_align: *block_align,
            samples: samples.clone(),
            dropped_before: dropped_before.saturating_add(self.0.dropped.swap(0, Ordering::AcqRel)),
        };
        match sender.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(chunk)) => {
                self.0
                    .dropped
                    .fetch_add(chunk.dropped_before.saturating_add(1), Ordering::AcqRel);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

impl LiveAudioReceiver {
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<LiveAudioChunk, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<LiveAudioChunk, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn is_active(&self) -> bool {
        self.tap.0.sender.lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|(id, _, _)| *id == self.generation)
        })
    }

    pub fn take_dropped(&self) -> u64 {
        self.tap.0.dropped.swap(0, Ordering::AcqRel)
    }
}

impl Drop for LiveAudioReceiver {
    fn drop(&mut self) {
        if let Ok(mut current) = self.tap.0.sender.lock()
            && current
                .as_ref()
                .is_some_and(|(id, _, _)| *id == self.generation)
        {
            *current = None;
            self.tap.0.attached.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod live_audio_tap_tests {
    use super::*;

    #[test]
    fn microphone_tap_overflow_is_nonblocking_bounded_and_counted() {
        let tap = LiveAudioTap::default();
        let receiver = tap.take_receiver(&[LiveAudioSource::Microphone]).unwrap();
        for index in 0..=LIVE_AUDIO_QUEUE_CAPACITY {
            tap.publish(&CapturePacket::AudioChunk {
                source_id: "windows.wasapi.microphone.default-capture".into(),
                timestamp_ns: index as u64,
                sample_rate: 48_000,
                channels: 1,
                bits_per_sample: 16,
                sample_type: AudioSampleType::PcmInteger,
                block_align: 2,
                samples: vec![0; 960],
                dropped_before: 0,
            });
        }
        assert_eq!(receiver.take_dropped(), 1);
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap().timestamp_ns,
            0
        );
        let mut queued = 1;
        while receiver.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, LIVE_AUDIO_QUEUE_CAPACITY);
        tap.close();
        assert!(!receiver.is_active());
    }

    #[test]
    fn microphone_consent_publishes_only_the_named_recording_input() {
        let tap = LiveAudioTap::default();
        let receiver = tap.take_receiver(&[LiveAudioSource::Microphone]).unwrap();
        let selected = "audio:microphone:participant";
        for (source, stamp) in [("audio:microphone:background", 1), (selected, 2)] {
            tap.publish_selected(
                &CapturePacket::AudioChunk {
                    source_id: source.into(),
                    timestamp_ns: stamp,
                    sample_rate: 48_000,
                    channels: 1,
                    bits_per_sample: 16,
                    sample_type: AudioSampleType::PcmInteger,
                    block_align: 2,
                    samples: vec![0; 960],
                    dropped_before: 0,
                },
                Some(selected),
            );
        }
        assert_eq!(receiver.try_recv().unwrap().timestamp_ns, 2);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn system_audio_is_published_only_when_that_recorded_source_is_selected() {
        let tap = LiveAudioTap::default();
        let receiver = tap.take_receiver(&[LiveAudioSource::SystemAudio]).unwrap();
        tap.publish(&CapturePacket::AudioChunk {
            source_id: "windows.wasapi.microphone.default-capture".into(),
            timestamp_ns: 1,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            sample_type: AudioSampleType::PcmInteger,
            block_align: 4,
            samples: vec![0; 1_920],
            dropped_before: 0,
        });
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        tap.publish(&CapturePacket::AudioChunk {
            source_id: "windows.wasapi.system-loopback.default-render".into(),
            timestamp_ns: 2,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            sample_type: AudioSampleType::PcmInteger,
            block_align: 4,
            samples: vec![0; 1_920],
            dropped_before: 0,
        });
        let chunk = receiver.try_recv().unwrap();
        assert_eq!(chunk.source, LiveAudioSource::SystemAudio);
        assert_eq!(chunk.timestamp_ns, 2);
        tap.close();
        assert!(!receiver.is_active());
    }
}

#[derive(Default, Clone)]
pub struct LiveFrameTap(Arc<LiveFrameTapInner>);

#[derive(Default)]
struct LiveFrameTapInner {
    sender: Mutex<Option<(u64, SyncSender<LiveDisplayFrame>)>>,
    submit_gate: Mutex<()>,
    generation: AtomicU64,
    dropped: AtomicU64,
    attached: AtomicBool,
}

pub struct LiveFrameReceiver {
    receiver: Receiver<LiveDisplayFrame>,
    tap: LiveFrameTap,
    generation: u64,
}

impl LiveFrameTap {
    pub fn is_attached(&self) -> bool {
        self.0.attached.load(Ordering::Acquire)
    }

    /// Create a single publisher subscription with two frames of capacity.
    pub fn take_receiver(&self) -> Result<LiveFrameReceiver, String> {
        let mut current = self
            .0
            .sender
            .lock()
            .map_err(|_| "Windows live display tap is unavailable")?;
        if current.is_some() {
            return Err("A Windows live display receiver is already attached.".into());
        }
        let (sender, receiver) = mpsc::sync_channel(LIVE_FRAME_QUEUE_CAPACITY);
        let generation = self.0.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.0.dropped.store(0, Ordering::Release);
        *current = Some((generation, sender));
        self.0.attached.store(true, Ordering::Release);
        Ok(LiveFrameReceiver {
            receiver,
            tap: self.clone(),
            generation,
        })
    }

    /// Close the publisher stream when native capture stops.
    pub fn close(&self) {
        let _gate = self.0.submit_gate.lock();
        self.detach_current();
    }

    fn publish(&self, mut frame: LiveDisplayFrame) {
        let Ok(mut current) = self.0.sender.lock() else {
            return;
        };
        let Some((_, sender)) = current.as_ref() else {
            return;
        };
        frame.dropped_before = self.0.dropped.swap(0, Ordering::AcqRel);
        // Keep the subscriber mutex through the nonblocking send. `close()`
        // then guarantees no producer can enqueue another frame after it
        // returns, which makes capture shutdown a strict live-feed barrier.
        let disconnected = match sender.try_send(frame) {
            Ok(()) => false,
            Err(TrySendError::Full(frame)) => {
                self.0
                    .dropped
                    .fetch_add(frame.dropped_before.saturating_add(1), Ordering::AcqRel);
                false
            }
            Err(TrySendError::Disconnected(_)) => true,
        };
        if disconnected {
            *current = None;
            self.0.attached.store(false, Ordering::Release);
        }
    }

    /// Publish an already bounded frame from the separate camera worker. The
    /// caller owns source selection and consent; this tap stays inert until a
    /// receiver is attached after server authorization.
    pub fn publish_frame(&self, frame: LiveDisplayFrame) {
        if frame.pixels.len() > MAX_FRAME_BYTES {
            self.0.dropped.fetch_add(1, Ordering::AcqRel);
            return;
        }
        self.publish(frame);
    }

    fn detach_current(&self) {
        if let Ok(mut current) = self.0.sender.lock() {
            *current = None;
            self.0.attached.store(false, Ordering::Release);
        }
    }

    fn detach(&self, generation: u64) {
        if let Ok(mut current) = self.0.sender.lock()
            && current
                .as_ref()
                .is_some_and(|(current, _)| *current == generation)
        {
            *current = None;
            self.0.attached.store(false, Ordering::Release);
        }
    }
}

impl LiveFrameReceiver {
    /// Serialize the final publish operation with capture shutdown. Once
    /// `close()` returns, no frame submission callback can still be running.
    pub fn with_active<R>(&self, submit: impl FnOnce() -> R) -> Option<R> {
        let _gate = self.tap.0.submit_gate.lock().ok()?;
        let active = self.tap.0.sender.lock().ok().is_some_and(|current| {
            current
                .as_ref()
                .is_some_and(|(id, _)| *id == self.generation)
        });
        active.then(submit)
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<LiveDisplayFrame, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn is_active(&self) -> bool {
        self.tap.0.sender.lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|(id, _)| *id == self.generation)
        })
    }

    pub fn take_dropped(&self) -> u64 {
        self.tap.0.dropped.swap(0, Ordering::AcqRel)
    }
}

impl Drop for LiveFrameReceiver {
    fn drop(&mut self) {
        self.tap.detach(self.generation);
    }
}

#[cfg(test)]
mod live_frame_tap_tests {
    use super::*;

    #[test]
    fn camera_frame_tap_is_inert_without_receiver_and_bounds_queue() {
        let tap = LiveFrameTap::default();
        let frame = |timestamp_ns| LiveDisplayFrame {
            source_id: "windows.camera.selected".into(),
            timestamp_ns,
            width: 2,
            height: 2,
            row_pitch: 8,
            pixel_format: "BGRA8".into(),
            pixels: vec![0; 16],
            dropped_before: 0,
        };
        tap.publish_frame(frame(1));
        let receiver = tap.take_receiver().unwrap();
        for timestamp in 2..=LIVE_FRAME_QUEUE_CAPACITY as u64 + 2 {
            tap.publish_frame(frame(timestamp));
        }
        assert_eq!(receiver.take_dropped(), 1);
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap().timestamp_ns,
            2
        );
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap().timestamp_ns,
            3
        );
        tap.close();
        assert!(!receiver.is_active());
    }
}

#[derive(Clone, Debug)]
pub struct MicrophoneDevice {
    pub id: String,
    pub label: String,
}

pub fn enumerate_microphones() -> Result<Vec<MicrophoneDevice>, CaptureError> {
    let enumerate = || {
        initialize_mta().ok().map_err(|error| error.to_string())?;
        let _apartment = ComApartment;
        let collection = wasapi::DeviceEnumerator::new()
            .and_then(|enumerator| enumerator.get_device_collection(Direction::Capture))
            .map_err(|error| error.to_string())?;
        (0..collection
            .get_nbr_devices()
            .map_err(|error| error.to_string())?)
            .map(|index| {
                let device = collection
                    .get_device_at_index(index)
                    .map_err(|error| error.to_string())?;
                Ok(MicrophoneDevice {
                    id: device.get_id().map_err(|error| error.to_string())?,
                    label: device
                        .get_friendlyname()
                        .map_err(|error| error.to_string())?,
                })
            })
            .collect::<Result<Vec<_>, String>>()
    };
    // Tauri's main thread may already be using a different COM apartment.
    thread::spawn(enumerate)
        .join()
        .map_err(|_| CaptureError::Wasapi("microphone discovery worker stopped".into()))?
        .map_err(|error| CaptureError::Wasapi(error.to_string()))
}

#[derive(Clone, Debug)]
pub struct InputEndpoint {
    pub device_id: String,
    pub label: String,
    pub source_id: String,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("no display sources were selected")]
    NoDisplaysSelected,
    #[error("selected Windows display was not found: {0}")]
    DisplayNotFound(String),
    #[error("selected display frame size exceeds the configured 32 MiB bound: {0}")]
    DisplayFrameTooLarge(String),
    #[error("Windows capture initialization failed: {0}")]
    WindowsCapture(String),
    #[error("Windows camera capture failed: {0}")]
    CameraCapture(String),
    #[error("selected camera device was not found: {0}")]
    CameraNotFound(String),
    #[error("WASAPI capture initialization failed: {0}")]
    Wasapi(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayDevice {
    /// Windows monitor device name used by Windows Graphics Capture.
    pub id: String,
    pub width: u32,
    pub height: u32,
}

/// Enumerate monitors using the same device identifiers accepted by
/// [`CaptureRuntime::start`]. These local identifiers are not host identity.
pub fn enumerate_displays() -> Result<Vec<DisplayDevice>, CaptureError> {
    Monitor::enumerate()
        .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?
        .iter()
        .map(|monitor| {
            Ok(DisplayDevice {
                id: monitor
                    .device_name()
                    .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?,
                width: monitor
                    .width()
                    .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?,
                height: monitor
                    .height()
                    .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?,
            })
        })
        .collect()
}

#[derive(Debug)]
pub enum CapturePacket {
    SourceStarted {
        source_id: String,
        timestamp_ns: u64,
    },
    CameraFrame {
        source_id: String,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        row_pitch: u32,
        pixel_format: &'static str,
        pixels: Vec<u8>,
        dropped_before: u64,
    },
    DisplayFrame {
        source_id: String,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        row_pitch: u32,
        pixel_format: String,
        /// BGRA/RGBA bytes as reported by the WGC frame pool; may contain row padding.
        pixels: Vec<u8>,
        /// Number of preceding frames dropped because the downstream queue was full.
        dropped_before: u64,
    },
    AudioChunk {
        source_id: String,
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        sample_type: AudioSampleType,
        block_align: u32,
        samples: Vec<u8>,
        /// Number of preceding chunks dropped because the downstream queue was full.
        dropped_before: u64,
    },
    SourceUnavailable {
        source_id: String,
        timestamp_ns: u64,
        reason: String,
    },
    PermissionDenied {
        source_id: String,
        timestamp_ns: u64,
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSampleType {
    PcmInteger,
    IeeeFloat,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DropCounts {
    pub camera_frames: u64,
    pub display_frames: u64,
    pub display_sources: Vec<(String, u64)>,
    pub input_sources: Vec<(String, u64)>,
    pub system_audio_chunks: u64,
    pub microphone_chunks: u64,
    pub source_failures: Vec<(String, u64, String)>,
}

#[derive(Default)]
struct DropCounters {
    display: AtomicU64,
    source_failures: Mutex<HashMap<String, (u64, String)>>,
}

impl DropCounters {
    fn record_source_failure(&self, source_id: &str, timestamp_ns: u64, reason: String) {
        if let Ok(mut failures) = self.source_failures.lock() {
            failures
                .entry(source_id.to_owned())
                .or_insert((timestamp_ns, reason));
        }
    }
}

#[derive(Clone)]
struct HandlerFlags {
    source_id: String,
    display_drops: Arc<AtomicU64>,
    live_tap: LiveFrameTap,
    clock_origin: Instant,
    sender: SyncSender<CapturePacket>,
    drops: Arc<DropCounters>,
}

struct DisplayHandler(HandlerFlags);

impl GraphicsCaptureApiHandler for DisplayHandler {
    type Flags = HandlerFlags;
    type Error = String;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self(context.flags))
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let width = frame.width();
        let height = frame.height();
        let mut buffer = frame.buffer().map_err(|error| error.to_string())?;
        if buffer.depth_pitch() as usize > MAX_FRAME_BYTES {
            return Err(format!(
                "display frame exceeds configured {} byte bound",
                MAX_FRAME_BYTES
            ));
        }
        let dropped_before = self.0.display_drops.swap(0, Ordering::Relaxed);
        let timestamp_ns = elapsed_ns(self.0.clock_origin);
        let pixels = buffer.as_raw_buffer().to_vec();
        if self.0.live_tap.is_attached() {
            self.0.live_tap.publish(LiveDisplayFrame {
                source_id: self.0.source_id.clone(),
                timestamp_ns,
                width,
                height,
                row_pitch: buffer.row_pitch(),
                pixel_format: format!("{:?}", buffer.color_format()),
                pixels: pixels.clone(),
                dropped_before: 0,
            });
        }
        let packet = CapturePacket::DisplayFrame {
            source_id: self.0.source_id.clone(),
            timestamp_ns,
            width,
            height,
            row_pitch: buffer.row_pitch(),
            pixel_format: format!("{:?}", buffer.color_format()),
            pixels,
            dropped_before,
        };

        match self.0.sender.try_send(packet) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let dropped = dropped_before.saturating_add(1);
                self.0.display_drops.fetch_add(dropped, Ordering::Relaxed);
                self.0.drops.display.fetch_add(dropped, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => capture_control.stop(),
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.0.drops.record_source_failure(
            &self.0.source_id,
            elapsed_ns(self.0.clock_origin),
            "Windows Graphics Capture item closed or display was disconnected".into(),
        );
        Ok(())
    }
}

/// Owns capture workers and a bounded media queue. The caller must drain
/// `recv_timeout` promptly and persist each packet before it can be considered
/// durable. Queue saturation is surfaced on the next packet's `dropped_before`
/// field and in `take_drop_counts`.
pub struct CaptureRuntime {
    receiver: Receiver<CapturePacket>,
    display_controls: Vec<CaptureControl<DisplayHandler, String>>,
    audio_workers: Vec<JoinHandle<()>>,
    camera_workers: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    drops: Arc<DropCounters>,
    display_drops: Vec<(String, Arc<AtomicU64>)>,
    input_drops: Vec<(String, Arc<AtomicU64>)>,
    live_microphone: Option<String>,
    live_tap: LiveFrameTap,
    live_audio_tap: LiveAudioTap,
    clock_origin: Instant,
}

impl CaptureRuntime {
    /// Start capture for the selected Windows monitor device names, such as
    /// `\\.\DISPLAY1`. Set `system_audio` and/or `microphone` as required by
    /// the session capture policy. Call this from a dedicated engine thread,
    /// not the Tauri UI or async runtime. Acquisition workers share one
    /// monotonic session origin.
    pub fn start(
        display_device_names: &[String],
        system_audio: bool,
        microphone: bool,
    ) -> Result<Self, CaptureError> {
        Self::start_with_camera(display_device_names, None, system_audio, microphone)
    }

    /// Start display/audio capture and optionally one explicitly selected
    /// physical camera. Device IDs come from [`enumerate_cameras`]. The camera
    /// is never silently substituted when the selected ID is absent.
    pub fn start_with_camera(
        display_device_names: &[String],
        camera_device_id: Option<&str>,
        system_audio: bool,
        microphone: bool,
    ) -> Result<Self, CaptureError> {
        Self::start_with_camera_and_live_taps(
            display_device_names,
            camera_device_id,
            system_audio,
            microphone,
            LiveFrameTap::default(),
            LiveAudioTap::default(),
        )
    }

    /// Start capture with an opt-in bounded live display fanout. The tap is
    /// inert until its receiver is attached after publisher authorization.
    pub fn start_with_camera_and_live_tap(
        display_device_names: &[String],
        camera_device_id: Option<&str>,
        system_audio: bool,
        microphone: bool,
        live_tap: LiveFrameTap,
    ) -> Result<Self, CaptureError> {
        Self::start_with_camera_and_live_taps(
            display_device_names,
            camera_device_id,
            system_audio,
            microphone,
            live_tap,
            LiveAudioTap::default(),
        )
    }

    pub fn start_with_camera_and_live_taps(
        display_device_names: &[String],
        camera_device_id: Option<&str>,
        system_audio: bool,
        microphone: bool,
        live_tap: LiveFrameTap,
        live_audio_tap: LiveAudioTap,
    ) -> Result<Self, CaptureError> {
        let cameras = camera_device_id
            .into_iter()
            .map(|id| InputEndpoint {
                device_id: id.to_owned(),
                label: "Camera".to_owned(),
                source_id: camera::CAMERA_SOURCE_ID.to_owned(),
            })
            .collect::<Vec<_>>();
        Self::start_sources(
            display_device_names,
            &cameras,
            &[],
            system_audio,
            microphone,
            live_tap,
            live_audio_tap,
        )
    }

    pub fn start_sources(
        display_device_names: &[String],
        cameras: &[InputEndpoint],
        microphones: &[InputEndpoint],
        system_audio: bool,
        default_microphone: bool,
        live_tap: LiveFrameTap,
        live_audio_tap: LiveAudioTap,
    ) -> Result<Self, CaptureError> {
        if display_device_names.is_empty() {
            return Err(CaptureError::NoDisplaysSelected);
        }

        let monitors = Monitor::enumerate()
            .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?;
        let selected_monitors = display_device_names
            .iter()
            .map(|requested_name| {
                let monitor = monitors
                    .iter()
                    .find(|monitor| {
                        monitor
                            .device_name()
                            .map(|name| name == *requested_name)
                            .unwrap_or(false)
                    })
                    .copied()
                    .ok_or_else(|| CaptureError::DisplayNotFound(requested_name.clone()))?;
                let source_id = monitor
                    .device_name()
                    .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?;
                let frame_bytes = (monitor.width().unwrap_or(u32::MAX) as u64)
                    .saturating_mul(monitor.height().unwrap_or(u32::MAX) as u64)
                    .saturating_mul(4);
                if frame_bytes > MAX_FRAME_BYTES as u64 {
                    return Err(CaptureError::DisplayFrameTooLarge(source_id));
                }
                Ok((source_id, monitor))
            })
            .collect::<Result<Vec<_>, CaptureError>>()?;
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let clock_origin = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(DropCounters::default());
        let mut runtime = Self {
            receiver,
            display_controls: Vec::new(),
            audio_workers: Vec::new(),
            camera_workers: Vec::new(),
            stop,
            drops,
            display_drops: Vec::new(),
            input_drops: Vec::new(),
            live_tap,
            live_audio_tap,
            live_microphone: microphones
                .first()
                .map(|source| source.source_id.clone())
                .or_else(|| {
                    default_microphone
                        .then(|| LiveAudioSource::Microphone.capture_source_id().to_owned())
                }),
            clock_origin,
        };

        for (source_id, monitor) in selected_monitors {
            let source_drops = Arc::new(AtomicU64::new(0));
            let flags = HandlerFlags {
                source_id: source_id.clone(),
                display_drops: Arc::clone(&source_drops),
                live_tap: runtime.live_tap.clone(),
                clock_origin,
                sender: sender.clone(),
                drops: runtime.drops.clone(),
            };
            let settings = Settings::new(
                monitor,
                CursorCaptureSettings::Default,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Rgba8,
                flags,
            );
            let control = DisplayHandler::start_free_threaded(settings)
                .map_err(|error| CaptureError::WindowsCapture(error.to_string()))?;
            runtime.display_controls.push(control);
            runtime.display_drops.push((source_id, source_drops));
        }

        let mut pending = Vec::new();
        let startup_deadline = Instant::now() + Duration::from_secs(12);
        for endpoint in cameras {
            let counter = Arc::new(AtomicU64::new(0));
            let (worker, ready) = camera::spawn_camera_worker(
                endpoint.clone(),
                sender.clone(),
                clock_origin,
                runtime.drops.clone(),
                counter.clone(),
                runtime.stop.clone(),
            )?;
            runtime.camera_workers.push(worker);
            runtime
                .input_drops
                .push((endpoint.source_id.clone(), counter));
            pending.push((endpoint.label.clone(), ready));
        }
        let mut audio = microphones
            .iter()
            .cloned()
            .map(AudioKind::Microphone)
            .collect::<Vec<_>>();
        if default_microphone {
            audio.push(AudioKind::DefaultMicrophone);
        }
        if system_audio {
            audio.push(AudioKind::SystemLoopback);
        }
        for kind in audio {
            let source_id = kind.source_id().to_owned();
            let label = match &kind {
                AudioKind::Microphone(endpoint) => endpoint.label.clone(),
                AudioKind::DefaultMicrophone => "Default microphone".to_owned(),
                AudioKind::SystemLoopback => "System audio".to_owned(),
            };
            let counter = Arc::new(AtomicU64::new(0));
            let (worker, ready) = spawn_audio_worker(
                kind,
                sender.clone(),
                clock_origin,
                runtime.drops.clone(),
                counter.clone(),
                runtime.stop.clone(),
            )?;
            runtime.audio_workers.push(worker);
            runtime.input_drops.push((source_id.clone(), counter));
            pending.push((label, ready));
        }

        for (label, ready) in pending {
            ready
                .recv_timeout(startup_deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| Err("device did not finish starting".into()))
                .map_err(|reason| CaptureError::WindowsCapture(format!("{label}: {reason}")))?;
        }
        Ok(runtime)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<CapturePacket, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn elapsed_ns(&self) -> u64 {
        elapsed_ns(self.clock_origin)
    }

    pub fn publish_live_audio(&self, packet: &CapturePacket) {
        self.live_audio_tap
            .publish_selected(packet, self.live_microphone.as_deref());
    }

    /// Read accumulated queue-overflow counts. The caller should turn nonzero
    /// counts into explicit coverage gaps in the local session journal.
    pub fn take_drop_counts(&self) -> DropCounts {
        let source_failures = self
            .drops
            .source_failures
            .lock()
            .map(|mut failures| {
                failures
                    .drain()
                    .map(|(source, (timestamp, reason))| (source, timestamp, reason))
                    .collect()
            })
            .unwrap_or_default();
        let input_sources = self
            .input_drops
            .iter()
            .map(|(source, counter)| (source.clone(), counter.swap(0, Ordering::Relaxed)))
            .filter(|(_, count)| *count > 0)
            .collect::<Vec<_>>();
        let count = |prefix: &str, legacy: &str| {
            input_sources
                .iter()
                .filter(|(source, _)| source.starts_with(prefix) || source == legacy)
                .map(|(_, count)| *count)
                .sum()
        };
        DropCounts {
            camera_frames: count("camera:", camera::CAMERA_SOURCE_ID),
            display_frames: self.drops.display.swap(0, Ordering::Relaxed),
            display_sources: self
                .display_drops
                .iter()
                .map(|(source, counter)| (source.clone(), counter.swap(0, Ordering::Relaxed)))
                .filter(|(_, count)| *count > 0)
                .collect(),
            system_audio_chunks: count(
                "audio:system:",
                LiveAudioSource::SystemAudio.capture_source_id(),
            ),
            microphone_chunks: count(
                "audio:microphone:",
                LiveAudioSource::Microphone.capture_source_id(),
            ),
            input_sources,
            source_failures,
        }
    }

    pub fn stop(mut self) -> Result<(), CaptureError> {
        self.stop_sources()
    }

    /// Stop all producers, join their workers, then consume every packet that
    /// was already accepted by the bounded queue before releasing it.
    pub fn stop_and_drain<F>(mut self, mut consume: F) -> (DropCounts, Result<(), CaptureError>)
    where
        F: FnMut(CapturePacket),
    {
        let stop_result = self.stop_sources();
        while let Ok(packet) = self.receiver.try_recv() {
            consume(packet);
        }
        (self.take_drop_counts(), stop_result)
    }

    fn stop_sources(&mut self) -> Result<(), CaptureError> {
        self.stop.store(true, Ordering::Relaxed);
        self.live_tap.close();
        self.live_audio_tap.close();
        let mut first_error = None;
        while let Some(control) = self.display_controls.pop() {
            if let Err(error) = control.stop() {
                first_error.get_or_insert_with(|| CaptureError::WindowsCapture(error.to_string()));
            }
        }
        for worker in self.audio_workers.drain(..) {
            if worker.join().is_err() {
                first_error.get_or_insert_with(|| {
                    CaptureError::WindowsCapture("audio capture worker panicked".into())
                });
            }
        }
        for worker in self.camera_workers.drain(..) {
            if worker.join().is_err() {
                first_error.get_or_insert_with(|| {
                    CaptureError::CameraCapture("camera capture worker panicked".into())
                });
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for CaptureRuntime {
    fn drop(&mut self) {
        self.live_tap.close();
        self.live_audio_tap.close();
        self.stop.store(true, Ordering::Relaxed);
        for control in self.display_controls.drain(..) {
            let _ = control.stop();
        }
        for worker in self.audio_workers.drain(..) {
            let _ = worker.join();
        }
        for worker in self.camera_workers.drain(..) {
            let _ = worker.join();
        }
    }
}

enum AudioKind {
    SystemLoopback,
    DefaultMicrophone,
    Microphone(InputEndpoint),
}

impl AudioKind {
    fn source_id(&self) -> &str {
        match self {
            Self::SystemLoopback => LiveAudioSource::SystemAudio.capture_source_id(),
            Self::DefaultMicrophone => LiveAudioSource::Microphone.capture_source_id(),
            Self::Microphone(endpoint) => &endpoint.source_id,
        }
    }
}

fn spawn_audio_worker(
    kind: AudioKind,
    sender: SyncSender<CapturePacket>,
    clock_origin: Instant,
    drops: Arc<DropCounters>,
    counter: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) -> Result<(JoinHandle<()>, Receiver<Result<(), String>>), CaptureError> {
    let (ready, started) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("proctoring-wasapi-input".into())
        .spawn(move || {
            if let Err(error) =
                run_audio_capture(&kind, &sender, clock_origin, &counter, &stop, &ready)
            {
                let _ = ready.try_send(Err(error.clone()));
                drops.record_source_failure(kind.source_id(), elapsed_ns(clock_origin), error);
            }
        })
        .map_err(|error| CaptureError::Wasapi(format!("could not start audio worker: {error}")))?;
    Ok((worker, started))
}

fn run_audio_capture(
    kind: &AudioKind,
    sender: &SyncSender<CapturePacket>,
    clock_origin: Instant,
    drop_counter: &AtomicU64,
    stop: &AtomicBool,
    ready: &SyncSender<Result<(), String>>,
) -> Result<(), String> {
    initialize_mta()
        .ok()
        .map_err(|error| format!("COM initialization failed: {error}"))?;
    let _com_apartment = ComApartment;

    let (mut client, stream_direction) = match kind {
        AudioKind::SystemLoopback => (
            AudioClient::new_default_device_client(Direction::Render)
                .map_err(|error| format!("default render endpoint unavailable: {error}"))?,
            Direction::Capture,
        ),
        AudioKind::DefaultMicrophone | AudioKind::Microphone(_) => {
            let device = wasapi::DeviceEnumerator::new()
                .and_then(|enumerator| match kind {
                    AudioKind::Microphone(endpoint) => enumerator.get_device(&endpoint.device_id),
                    _ => enumerator.get_default_device(Direction::Capture),
                })
                .map_err(|error| format!("microphone unavailable: {error}"))?;
            (
                device
                    .get_iaudioclient()
                    .map_err(|error| format!("microphone stream unavailable: {error}"))?,
                Direction::Capture,
            )
        }
    };
    let format = client
        .get_mixformat()
        .map_err(|error| format!("audio mix format unavailable: {error}"))?;
    let sample_type = format
        .get_subformat()
        .map_err(|error| format!("WASAPI sample format is unsupported: {error}"))?;
    let block_align = format.get_blockalign() as usize;
    if block_align == 0 {
        return Err("WASAPI reported a zero audio block alignment".into());
    }
    client
        .initialize_client(
            &format,
            stream_direction,
            StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: 300_000,
            },
            None,
        )
        .map_err(|error| format!("WASAPI stream initialization failed: {error}"))?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|error| format!("WASAPI capture client unavailable: {error}"))?;
    client
        .start_stream()
        .map_err(|error| format!("WASAPI could not start capture: {error}"))?;
    let _ = ready.try_send(Ok(()));

    while !stop.load(Ordering::Relaxed) {
        match capture.get_next_packet_size() {
            Ok(Some(frames)) if frames > 0 => {
                let byte_len = (frames as usize)
                    .checked_mul(block_align)
                    .filter(|bytes| *bytes <= MAX_AUDIO_PACKET_BYTES)
                    .ok_or_else(|| {
                        format!("WASAPI packet exceeds {MAX_AUDIO_PACKET_BYTES} bytes")
                    })?;
                let mut samples = vec![0_u8; byte_len];
                let (frames_read, _) = capture
                    .read_from_device(&mut samples)
                    .map_err(|error| format!("WASAPI packet read failed: {error}"))?;
                samples.truncate((frames_read as usize).saturating_mul(block_align));
                let dropped_before = drop_counter.swap(0, Ordering::Relaxed);
                let packet = CapturePacket::AudioChunk {
                    source_id: kind.source_id().into(),
                    timestamp_ns: elapsed_ns(clock_origin),
                    sample_rate: format.get_samplespersec(),
                    channels: format.get_nchannels(),
                    bits_per_sample: format.get_bitspersample(),
                    sample_type: match sample_type {
                        SampleType::Int => AudioSampleType::PcmInteger,
                        SampleType::Float => AudioSampleType::IeeeFloat,
                    },
                    block_align: block_align as u32,
                    samples,
                    dropped_before,
                };
                match sender.try_send(packet) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        drop_counter.fetch_add(dropped_before.saturating_add(1), Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Ok(_) => thread::sleep(AUDIO_POLL_INTERVAL),
            Err(error) => return Err(format!("WASAPI device interrupted: {error}")),
        }
    }

    let _ = client.stop_stream();
    Ok(())
}

fn elapsed_ns(origin: Instant) -> u64 {
    origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: this guard is created only after initialize_mta succeeds and
        // is dropped on the same capture thread after all local WASAPI objects.
        unsafe { wasapi::deinitialize() };
    }
}
