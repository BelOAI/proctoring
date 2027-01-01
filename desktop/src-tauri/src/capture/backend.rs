use serde::Serialize;

#[derive(Clone, Debug)]
pub struct SourceDescriptor {
    pub id: String,
    pub label: String,
    pub kind: SourceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Camera,
    Display,
    Microphone,
    SystemAudio,
}

#[derive(Clone, Debug, Serialize)]
pub struct CapturedFrame {
    /// Monotonic timestamp in nanoseconds from the session clock.
    pub timestamp_ns: u64,
    pub source_id: String,
    pub payload: Vec<u8>,
}

/// One bounded unit from a capture backend. `next_event` returns at most one
/// event and must never wait for a device, worker thread, or queue slot.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "eventType", rename_all = "camelCase")]
pub enum CaptureEvent {
    VideoFrame {
        frame: CapturedFrame,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    AudioSamples {
        timestamp_ns: u64,
        source_id: String,
        sample_rate_hz: u32,
        channels: u16,
        pcm_i16: Vec<i16>,
    },
    Coverage(CoverageEvent),
}

#[derive(Clone, Debug, Serialize)]
pub enum CoverageEvent {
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
    SourceUnavailable {
        source_id: String,
        timestamp_ns: u64,
        reason: String,
    },
    TopologyChanged {
        timestamp_ns: u64,
        source_ids: Vec<String>,
    },
}

#[derive(Debug)]
pub enum CaptureError {
    PermissionDenied { source: SourceKind },
    DeviceUnavailable { source: SourceKind },
    UnsupportedPlatform,
    Backend(String),
}

/// Implemented by platform-specific ScreenCaptureKit/AVFoundation,
/// Windows Graphics Capture/WASAPI, or PipeWire/X11 modules.
///
/// `next_event` is a nonblocking poll that returns one event or `None` when no
/// event is currently available. Implementations must bound queued event count
/// and per-event payload size, report overflow as coverage gaps, and never
/// silently discard source coverage. This is the engine boundary, not a
/// promise that every platform exists yet.
pub trait CaptureBackend: Send {
    fn enumerate_sources(&mut self) -> Result<Vec<SourceDescriptor>, CaptureError>;
    fn start(
        &mut self,
        source_ids: &[String],
        common_clock_origin_ns: u64,
    ) -> Result<(), CaptureError>;
    fn next_event(&mut self) -> Result<Option<CaptureEvent>, CaptureError>;
    fn stop(&mut self) -> Result<(), CaptureError>;
}
