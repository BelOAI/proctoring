//! Stable, narrow seam for future shared native platform capture interfaces.
//!
//! Backends must own capture/encoding work away from Tauri's UI and Tokio
//! threads, use bounded queues, and report gaps rather than silently dropping
//! source coverage. Current macOS and Linux runtimes connect through
//! platform-specific adapters; Windows now writes bounded media segments.

use serde::Serialize;

// Device identifiers can contain serials and exceed the evidence source ID limit.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn device_source_id(kind: &str, device_id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{kind}:{:x}", Sha256::digest(device_id.as_bytes()))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureAvailability {
    pub state: &'static str,
    pub platform: &'static str,
    pub required_sources: Vec<&'static str>,
    pub note: &'static str,
}

pub fn availability() -> CaptureAvailability {
    #[cfg(target_os = "macos")]
    {
        return CaptureAvailability {
            state: "available",
            platform: "macos",
            required_sources: vec!["camera", "display", "microphone", "systemAudio"],
            note: "macOS capture is connected to local segment storage; packaged device and recovery qualification is pending.",
        };
    }
    #[cfg(target_os = "windows")]
    {
        return CaptureAvailability {
            state: "available",
            platform: "windows",
            required_sources: vec!["camera", "display", "microphone", "systemAudio"],
            note: "Windows camera/display/audio segments are connected to the local journal; packaged device and recovery qualification is pending.",
        };
    }
    #[cfg(target_os = "linux")]
    {
        return CaptureAvailability {
            state: "permission_required",
            platform: "linux",
            required_sources: vec!["display", "microphone", "systemAudio"],
            note: "Linux Wayland display/audio recording connects through portal capture and FFmpeg; encoder packaging, camera/X11, and device qualification remain incomplete.",
        };
    }
    #[allow(unreachable_code)]
    CaptureAvailability {
        state: "not_implemented",
        platform: std::env::consts::OS,
        required_sources: vec!["camera", "display", "microphone", "systemAudio"],
        note: "Native capture backend is not connected; recording is unavailable.",
    }
}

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
