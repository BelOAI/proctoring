//! Stable, narrow seam for future shared native platform capture interfaces.
//!
//! Backends must own capture/encoding work away from Tauri's UI and Tokio
//! threads, use bounded queues, and report gaps rather than silently dropping
//! source coverage. Current macOS and Linux runtimes connect through
//! platform-specific adapters; Windows now writes bounded media segments.

use serde::Serialize;

// Device identifiers can contain serials and exceed the evidence source ID limit.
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

// Only the virtual backend and its encoder adapters use this event API.
#[cfg(feature = "ci-virtual-capture")]
mod backend;
#[cfg(feature = "ci-virtual-capture")]
pub(crate) use backend::*;
