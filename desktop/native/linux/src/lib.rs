//! Linux capture primitives for X11 and Wayland desktops.
//!
//! Wayland display access is requested through the XDG ScreenCast portal. The
//! portal grants an FD and stream identifiers restricted to the chosen source;
//! it does not grant access to arbitrary compositor surfaces. Audio capture is
//! opened as an explicitly selected PipeWire input device. Both audio and
//! display timestamps use the caller's shared [`SessionClock`].

#![cfg(target_os = "linux")]

mod activity;
mod audio;
mod clock;
mod portal;
mod video;
mod x11;

pub use activity::{
    LinuxInputActivityError, LinuxProcessSnapshot, LinuxProcessSnapshotError, X11InputSampler,
    snapshot_linux_processes,
};
pub use audio::{AudioCapture, AudioDevice, AudioMessage, AudioRole, enumerate_audio_devices};
pub use clock::SessionClock;
pub use portal::{PortalCameraSession, PortalDisplaySession, PortalStream};
pub use video::{CameraDevice, VideoCapture, VideoEvent, VideoFrame};
pub use x11::{X11Display, X11DisplaySession, X11Error, X11VideoCapture, enumerate_displays};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("capture permission was denied by the desktop or audio service")]
    PermissionDenied,
    #[error("capture source is not available: {0}")]
    SourceUnavailable(String),
    #[error("capture source is unsupported: {0}")]
    Unsupported(String),
    #[error("capture operation failed: {0}")]
    Backend(String),
}

impl CaptureError {
    pub(crate) fn from_cpal(error: cpal::Error) -> Self {
        match error.kind() {
            cpal::ErrorKind::PermissionDenied => Self::PermissionDenied,
            cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::HostUnavailable => {
                Self::SourceUnavailable(error.to_string())
            }
            _ => Self::Backend(error.to_string()),
        }
    }
}
