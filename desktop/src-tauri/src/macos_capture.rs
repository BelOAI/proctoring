//! Rust-side adapter contract for the native macOS capture/segment package.
//!
//! This module uses the SwiftPM target's C ABI shim. The target build script
//! compiles and links it only for macOS; packaged capture and physical-device
//! behavior still require platform qualification.

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, NulError},
    os::raw::{c_char, c_int, c_void},
    path::Path,
    ptr::{self, NonNull},
};
use thiserror::Error;
use uuid::Uuid;

/// Source inventory returned by the native ScreenCaptureKit/AVFoundation
/// backend. `id` is the stable native source identifier used for admission.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacSource {
    pub id: String,
    pub label: String,
    pub kind: MacSourceKind,
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MacSourceKind {
    Display,
    Camera,
    Microphone,
    SystemAudio,
}

/// Durable outputs and gaps produced by the native segment worker. The native
/// shim must return finalized files only after its fsync/atomic-rename path;
/// an uploaded/stored signal must not be inferred here.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MacCaptureEvent {
    SegmentFinalized {
        object_id: Uuid,
        source_id: String,
        segment_index: u64,
        started_at_ms: i64,
        ended_at_ms: i64,
        content_type: String,
        path: String,
        size_bytes: i64,
    },
    CoverageGap {
        source_id: String,
        started_at_ms: i64,
        ended_at_ms: i64,
        reason: String,
    },
    SourceFailure {
        source_id: String,
        reason: String,
        preserved_temporary_file: Option<String>,
    },
    InputActivityWindow {
        started_at_ns: u64,
        ended_at_ns: u64,
        state: String,
        counts: MacInputSignalCounts,
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacInputSignalCounts {
    pub key_presses: u32,
    pub pointer_moves: u32,
    pub pointer_clicks: u32,
    pub scroll_events: u32,
    pub dropped_events: u32,
}

#[derive(Debug, Error)]
pub enum MacCaptureError {
    #[cfg(not(target_os = "macos"))]
    #[error("native macOS capture backend is unavailable on this platform")]
    UnsupportedPlatform,
    #[error("native capture adapter error: {0}")]
    Native(String),
    #[error("native capture returned malformed JSON: {0}")]
    MalformedResponse(#[from] serde_json::Error),
    #[error("native capture string contains an embedded NUL")]
    InvalidString(#[from] NulError),
    #[error("native capture returned a null handle")]
    NullHandle,
}

#[cfg(target_os = "macos")]
mod ffi {
    use super::{c_char, c_int, c_void};

    // C ABI required from the Swift/Objective-C bridge. Returned strings are
    // UTF-8, malloc-owned by the shim, and released with
    // `proctoring_macos_capture_free_string`.
    unsafe extern "C" {
        pub fn proctoring_macos_capture_set_reviewer_feed(
            handle: *mut c_void,
            context: *const c_void,
            subscribed: unsafe extern "C" fn(*const c_void, *const c_char) -> bool,
            video: unsafe extern "C" fn(
                *const c_void,
                *const c_char,
                u32,
                u32,
                u32,
                *const u8,
                usize,
            ),
            audio: unsafe extern "C" fn(
                *const c_void,
                *const c_char,
                u64,
                u32,
                u16,
                u16,
                u32,
                bool,
                *const u8,
                usize,
            ),
        );
        pub fn proctoring_macos_process_snapshot(
            result_json: *mut *mut c_char,
            error_message: *mut *mut c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_enumerate(
            result_json: *mut *mut c_char,
            error_message: *mut *mut c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_create(
            session_id: *const c_char,
            output_directory: *const c_char,
            origin_nanoseconds: u64,
            next_segment_indices_json: *const c_char,
            handle: *mut *mut c_void,
            error_message: *mut *mut c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_start(
            handle: *mut c_void,
            source_ids_json: *const c_char,
            error_message: *mut *mut c_char,
        ) -> c_int;
        /// Return 1 for an event, 0 for timeout, or -1 for error.
        pub fn proctoring_macos_capture_next_event(
            handle: *mut c_void,
            timeout_ms: u32,
            event_json: *mut *mut c_char,
            error_message: *mut *mut c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_preview(
            handle: *mut c_void,
            source_id: *const c_char,
            width: *mut u32,
            height: *mut u32,
            pixels: *mut *mut u8,
            pixel_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_select_live_display(
            handle: *mut c_void,
            source_id: *const c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_set_live_frames(
            handle: *mut c_void,
            enabled: c_int,
        ) -> c_int;
        pub fn proctoring_macos_capture_next_live_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            source_id: *mut *mut c_char,
            timestamp_ns: *mut u64,
            width: *mut u32,
            height: *mut u32,
            bytes_per_row: *mut u32,
            dropped_before: *mut u64,
            pixels: *mut *mut u8,
            pixel_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_free_live_pixels(pixels: *mut u8);
        pub fn proctoring_macos_capture_set_live_audio(
            handle: *mut c_void,
            enabled: c_int,
        ) -> c_int;
        pub fn proctoring_macos_capture_next_live_audio(
            handle: *mut c_void,
            timestamp_ns: *mut u64,
            sample_rate: *mut u32,
            channels: *mut u16,
            bits_per_sample: *mut u16,
            is_float: *mut c_int,
            block_align: *mut u32,
            dropped_before: *mut u64,
            samples: *mut *mut u8,
            sample_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_free_live_audio(samples: *mut u8);
        pub fn proctoring_macos_capture_set_live_system_audio(
            handle: *mut c_void,
            enabled: c_int,
        ) -> c_int;
        pub fn proctoring_macos_capture_next_live_system_audio(
            handle: *mut c_void,
            timestamp_ns: *mut u64,
            sample_rate: *mut u32,
            channels: *mut u16,
            bits_per_sample: *mut u16,
            is_float: *mut c_int,
            block_align: *mut u32,
            dropped_before: *mut u64,
            samples: *mut *mut u8,
            sample_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_set_live_camera(
            handle: *mut c_void,
            enabled: c_int,
        ) -> c_int;
        pub fn proctoring_macos_capture_next_live_camera_frame(
            handle: *mut c_void,
            source_id: *mut *mut c_char,
            timestamp_ns: *mut u64,
            width: *mut u32,
            height: *mut u32,
            bytes_per_row: *mut u32,
            dropped_before: *mut u64,
            pixels: *mut *mut u8,
            pixel_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_free_live_camera_pixels(pixels: *mut u8);
        pub fn proctoring_macos_capture_set_gaze_analysis(
            handle: *mut c_void,
            enabled: c_int,
            sample_interval_ms: u32,
        ) -> c_int;
        pub fn proctoring_macos_capture_next_gaze_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            source_id: *mut *mut c_char,
            timestamp_ns: *mut u64,
            width: *mut u32,
            height: *mut u32,
            bytes_per_row: *mut u32,
            dropped_before: *mut u64,
            pixels: *mut *mut u8,
            pixel_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_free_gaze_pixels(pixels: *mut u8);
        pub fn proctoring_macos_capture_next_ocr_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            source_id: *mut *mut c_char,
            timestamp_ns: *mut u64,
            width: *mut u32,
            height: *mut u32,
            bytes_per_row: *mut u32,
            dropped_before: *mut u64,
            pixels: *mut *mut u8,
            pixel_count: *mut usize,
        ) -> c_int;
        pub fn proctoring_macos_capture_free_ocr_pixels(pixels: *mut u8);
        pub fn proctoring_macos_capture_stop(
            handle: *mut c_void,
            error_message: *mut *mut c_char,
        ) -> c_int;
        pub fn proctoring_macos_capture_destroy(handle: *mut c_void);
        pub fn proctoring_macos_capture_free_string(value: *mut c_char);
        pub fn proctoring_macos_capture_host_time_nanoseconds() -> u64;
        pub fn proctoring_macos_capture_display_bounds(
            display_id: u32,
            x: *mut i32,
            y: *mut i32,
            width: *mut u32,
            height: *mut u32,
        ) -> c_int;
    }
}

/// Owns one native capture/segment worker. Keep it on one dedicated blocking
/// worker thread: do not call capture or encoding methods on a Tauri UI or
/// Tokio async-runtime thread.
#[cfg(target_os = "macos")]
pub struct MacCaptureEngine {
    handle: NonNull<c_void>,
    reviewer_feed: Option<Box<ReviewerFeed>>,
    stopped: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacProcessSnapshot {
    pub names: Vec<String>,
    pub partial: bool,
    pub incomplete: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct MacLiveFrame {
    pub source_id: String,
    pub timestamp_nanoseconds: u64,
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    pub dropped_before: u64,
    pub pixels: Vec<u8>,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct MacLiveAudio {
    pub timestamp_nanoseconds: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub is_float: bool,
    pub block_align: u32,
    pub dropped_before: u64,
    pub samples: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct MacDisplayBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "macos")]
impl MacCaptureEngine {
    pub fn display_bounds(display_id: u32) -> Result<MacDisplayBounds, MacCaptureError> {
        let mut x = 0;
        let mut y = 0;
        let mut width = 0;
        let mut height = 0;
        let status = unsafe {
            ffi::proctoring_macos_capture_display_bounds(
                display_id,
                &mut x,
                &mut y,
                &mut width,
                &mut height,
            )
        };
        if status != 0 || width == 0 || height == 0 {
            return Err(MacCaptureError::Native(
                "selected macOS display bounds are unavailable".into(),
            ));
        }
        Ok(MacDisplayBounds {
            x,
            y,
            width,
            height,
        })
    }

    /// Uses the CoreMedia host clock shared by native capture sample PTS.
    pub fn host_time_nanoseconds() -> u64 {
        // SAFETY: the native function has no arguments and returns a scalar.
        unsafe { ffi::proctoring_macos_capture_host_time_nanoseconds() }
    }

    /// Reads only Launch Services application executable basenames. This
    /// public API omits background/non-GUI processes, so results are partial.
    pub fn process_snapshot() -> Result<MacProcessSnapshot, MacCaptureError> {
        let mut result = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: both output pointers are valid for the duration of the call.
        let status = unsafe { ffi::proctoring_macos_process_snapshot(&mut result, &mut error) };
        if status != 0 {
            return Err(native_error(error, "process snapshot failed"));
        }
        let json = take_native_string(result)?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn enumerate_sources() -> Result<Vec<MacSource>, MacCaptureError> {
        let mut result = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: both out-pointers are valid for the duration of the call.
        let status = unsafe { ffi::proctoring_macos_capture_enumerate(&mut result, &mut error) };
        if status != 0 {
            return Err(native_error(error, "source enumeration failed"));
        }
        let json = take_native_string(result)?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn create(
        session_id: Uuid,
        output_directory: &Path,
        origin_nanoseconds: u64,
        next_segment_indices: &HashMap<String, u64>,
    ) -> Result<Self, MacCaptureError> {
        let session_id = CString::new(session_id.to_string())?;
        let output_directory = CString::new(output_directory.to_string_lossy().as_bytes())?;
        let next_segment_indices = CString::new(serde_json::to_vec(next_segment_indices)?)?;
        let mut handle = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: strings and out-pointers are live for the call; the native
        // implementation owns the returned opaque handle until destroy().
        let status = unsafe {
            ffi::proctoring_macos_capture_create(
                session_id.as_ptr(),
                output_directory.as_ptr(),
                origin_nanoseconds,
                next_segment_indices.as_ptr(),
                &mut handle,
                &mut error,
            )
        };
        if status != 0 {
            return Err(native_error(error, "capture creation failed"));
        }
        Ok(Self {
            handle: NonNull::new(handle).ok_or(MacCaptureError::NullHandle)?,
            reviewer_feed: None,
            stopped: false,
        })
    }

    pub(crate) fn set_reviewer_feed(
        &mut self,
        live: crate::reviewer_live::ReviewerLive,
        recording_id: String,
    ) {
        let feed = Box::new(ReviewerFeed { live, recording_id });
        let context = (&*feed as *const ReviewerFeed).cast();
        // Swift stops its consumer before destroy returns, so the boxed context
        // stays valid through all callbacks.
        unsafe {
            ffi::proctoring_macos_capture_set_reviewer_feed(
                self.handle.as_ptr(),
                context,
                reviewer_subscribed,
                reviewer_video,
                reviewer_audio,
            );
        }
        self.reviewer_feed = Some(feed);
    }

    pub(crate) fn stop_reviewer_feed(&self) {
        if let Some(feed) = self.reviewer_feed.as_ref() {
            feed.live.stop_capture(&feed.recording_id);
        }
    }

    pub fn start(&mut self, source_ids: &[String]) -> Result<(), MacCaptureError> {
        let json = CString::new(serde_json::to_vec(source_ids).map_err(|e| {
            MacCaptureError::Native(format!("could not encode source selection: {e}"))
        })?)?;
        let mut error = ptr::null_mut();
        // SAFETY: handle is owned by self and json remains live during call.
        let status = unsafe {
            ffi::proctoring_macos_capture_start(self.handle.as_ptr(), json.as_ptr(), &mut error)
        };
        check_status(status, error, "capture start failed")
    }

    /// Wait for one finalized-segment, coverage-gap, or source-failure event.
    /// Returns `None` on timeout. Native implementations must keep this poll
    /// queue bounded and surface overflow as coverage events.
    pub fn next_event(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<MacCaptureEvent>, MacCaptureError> {
        let mut event = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: handle is owned by self and out-pointers are valid.
        let status = unsafe {
            ffi::proctoring_macos_capture_next_event(
                self.handle.as_ptr(),
                timeout_ms,
                &mut event,
                &mut error,
            )
        };
        match status {
            1 => {
                let json = take_native_string(event)?;
                Ok(Some(serde_json::from_str(&json)?))
            }
            0 => Ok(None),
            _ => Err(native_error(error, "capture event polling failed")),
        }
    }

    pub fn preview(
        &mut self,
        source_id: &str,
    ) -> Result<Option<crate::recording_preview::Sample>, MacCaptureError> {
        let source_id = CString::new(source_id)?;
        let (mut width, mut height, mut count) = (0, 0, 0);
        let mut pixels = ptr::null_mut();
        // The Swift bridge returns a malloc-owned, bounded RGB image.
        let result = unsafe {
            ffi::proctoring_macos_capture_preview(
                self.handle.as_ptr(),
                source_id.as_ptr(),
                &mut width,
                &mut height,
                &mut pixels,
                &mut count,
            )
        };
        use crate::recording_preview::{Sample, Thumbnail};
        if result == 2 && width <= 10_000 {
            return Ok(Some(Sample::Audio(width as f32 / 10_000.0)));
        }
        if result == 0 {
            return Ok(None);
        }
        if result != 1
            || pixels.is_null()
            || !(1..=640).contains(&width)
            || !(1..=640).contains(&height)
            || count != (width * height * 3) as usize
        {
            if !pixels.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_live_pixels(pixels) };
            }
            return Err(MacCaptureError::Native(
                "Invalid video preview frame.".into(),
            ));
        }
        let rgb = unsafe { std::slice::from_raw_parts(pixels, count) }.to_vec();
        unsafe { ffi::proctoring_macos_capture_free_live_pixels(pixels) };
        Ok(Some(Sample::Video(std::sync::Arc::new(Thumbnail {
            width,
            height,
            rgb,
        }))))
    }

    pub fn select_live_display(&mut self, source_id: &str) -> Result<(), MacCaptureError> {
        let source_id = CString::new(source_id)?;
        let status = unsafe {
            ffi::proctoring_macos_capture_select_live_display(
                self.handle.as_ptr(),
                source_id.as_ptr(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "Could not select the live display.".into(),
            ))
        }
    }

    pub fn set_live_frames_enabled(&mut self, enabled: bool) -> Result<(), MacCaptureError> {
        let status = unsafe {
            ffi::proctoring_macos_capture_set_live_frames(
                self.handle.as_ptr(),
                if enabled { 1 } else { 0 },
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "could not change native live-frame state".into(),
            ))
        }
    }

    pub fn set_live_audio_enabled(&mut self, enabled: bool) -> Result<(), MacCaptureError> {
        let status = unsafe {
            ffi::proctoring_macos_capture_set_live_audio(self.handle.as_ptr(), i32::from(enabled))
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "could not change native live-audio state".into(),
            ))
        }
    }

    pub fn next_live_audio(&mut self) -> Result<Option<MacLiveAudio>, MacCaptureError> {
        let (mut timestamp_ns, mut sample_rate, mut channels, mut bits_per_sample, mut is_float) =
            (0, 0, 0, 0, 0);
        let (mut block_align, mut dropped_before, mut samples, mut sample_count) =
            (0, 0, ptr::null_mut(), 0_usize);
        let status = unsafe {
            ffi::proctoring_macos_capture_next_live_audio(
                self.handle.as_ptr(),
                &mut timestamp_ns,
                &mut sample_rate,
                &mut channels,
                &mut bits_per_sample,
                &mut is_float,
                &mut block_align,
                &mut dropped_before,
                &mut samples,
                &mut sample_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native live-audio queue failed".into(),
            ));
        }
        if samples.is_null() || sample_count == 0 || sample_count > 256 * 1024 {
            if !samples.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_live_audio(samples) };
            }
            return Err(MacCaptureError::Native(
                "native live audio has invalid bounded storage".into(),
            ));
        }
        let bytes = unsafe { std::slice::from_raw_parts(samples, sample_count).to_vec() };
        unsafe { ffi::proctoring_macos_capture_free_live_audio(samples) };
        Ok(Some(MacLiveAudio {
            timestamp_nanoseconds: timestamp_ns,
            sample_rate,
            channels,
            bits_per_sample,
            is_float: is_float != 0,
            block_align,
            dropped_before,
            samples: bytes,
        }))
    }

    pub fn set_live_system_audio_enabled(&mut self, enabled: bool) -> Result<(), MacCaptureError> {
        let status = unsafe {
            ffi::proctoring_macos_capture_set_live_system_audio(
                self.handle.as_ptr(),
                i32::from(enabled),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "could not change native live system-audio state".into(),
            ))
        }
    }

    pub fn next_live_system_audio(&mut self) -> Result<Option<MacLiveAudio>, MacCaptureError> {
        let (mut timestamp_ns, mut sample_rate, mut channels, mut bits_per_sample, mut is_float) =
            (0, 0, 0, 0, 0);
        let (mut block_align, mut dropped_before, mut samples, mut sample_count) =
            (0, 0, ptr::null_mut(), 0_usize);
        let status = unsafe {
            ffi::proctoring_macos_capture_next_live_system_audio(
                self.handle.as_ptr(),
                &mut timestamp_ns,
                &mut sample_rate,
                &mut channels,
                &mut bits_per_sample,
                &mut is_float,
                &mut block_align,
                &mut dropped_before,
                &mut samples,
                &mut sample_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native live system-audio queue failed".into(),
            ));
        }
        if samples.is_null() || sample_count == 0 || sample_count > 256 * 1024 {
            if !samples.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_live_audio(samples) };
            }
            return Err(MacCaptureError::Native(
                "native live system audio has invalid bounded storage".into(),
            ));
        }
        let bytes = unsafe { std::slice::from_raw_parts(samples, sample_count).to_vec() };
        unsafe { ffi::proctoring_macos_capture_free_live_audio(samples) };
        Ok(Some(MacLiveAudio {
            timestamp_nanoseconds: timestamp_ns,
            sample_rate,
            channels,
            bits_per_sample,
            is_float: is_float != 0,
            block_align,
            dropped_before,
            samples: bytes,
        }))
    }

    pub fn set_live_camera_enabled(&mut self, enabled: bool) -> Result<(), MacCaptureError> {
        let status = unsafe {
            ffi::proctoring_macos_capture_set_live_camera(self.handle.as_ptr(), i32::from(enabled))
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "could not change native live-camera state".into(),
            ))
        }
    }

    pub fn next_live_camera_frame(&mut self) -> Result<Option<MacLiveFrame>, MacCaptureError> {
        let mut source_id = ptr::null_mut();
        let (mut timestamp_ns, mut width, mut height, mut bytes_per_row, mut dropped_before) =
            (0, 0, 0, 0, 0);
        let (mut pixels, mut pixel_count) = (ptr::null_mut(), 0_usize);
        let status = unsafe {
            ffi::proctoring_macos_capture_next_live_camera_frame(
                self.handle.as_ptr(),
                &mut source_id,
                &mut timestamp_ns,
                &mut width,
                &mut height,
                &mut bytes_per_row,
                &mut dropped_before,
                &mut pixels,
                &mut pixel_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native live-camera queue failed".into(),
            ));
        }
        if pixels.is_null() || pixel_count == 0 || pixel_count > 32 * 1024 * 1024 {
            if !pixels.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_live_camera_pixels(pixels) };
            }
            if !source_id.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_string(source_id) };
            }
            return Err(MacCaptureError::Native(
                "native live camera frame has invalid bounded pixel storage".into(),
            ));
        }
        let pixels_vec = unsafe { std::slice::from_raw_parts(pixels, pixel_count).to_vec() };
        unsafe { ffi::proctoring_macos_capture_free_live_camera_pixels(pixels) };
        let source_id = take_native_string(source_id)?;
        Ok(Some(MacLiveFrame {
            source_id,
            timestamp_nanoseconds: timestamp_ns,
            width,
            height,
            bytes_per_row,
            dropped_before,
            pixels: pixels_vec,
        }))
    }

    pub fn set_gaze_analysis_enabled(
        &mut self,
        enabled: bool,
        sample_interval_ms: u32,
    ) -> Result<(), MacCaptureError> {
        let interval = sample_interval_ms.clamp(1_000, 5_000);
        let status = unsafe {
            ffi::proctoring_macos_capture_set_gaze_analysis(
                self.handle.as_ptr(),
                if enabled { 1 } else { 0 },
                interval,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(MacCaptureError::Native(
                "could not change native gaze-analysis state".into(),
            ))
        }
    }

    /// Poll one bounded camera frame from the native latest-frame-wins queue.
    /// The native allocation is freed before returning to the Rust worker.
    pub fn next_gaze_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<MacLiveFrame>, MacCaptureError> {
        let mut source_id = ptr::null_mut();
        let mut timestamp_ns = 0;
        let mut width = 0;
        let mut height = 0;
        let mut bytes_per_row = 0;
        let mut dropped_before = 0;
        let mut pixels = ptr::null_mut();
        let mut pixel_count = 0_usize;
        let status = unsafe {
            ffi::proctoring_macos_capture_next_gaze_frame(
                self.handle.as_ptr(),
                timeout_ms,
                &mut source_id,
                &mut timestamp_ns,
                &mut width,
                &mut height,
                &mut bytes_per_row,
                &mut dropped_before,
                &mut pixels,
                &mut pixel_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native gaze-analysis frame queue failed".into(),
            ));
        }
        if pixels.is_null() || pixel_count == 0 || pixel_count > 64 * 1024 * 1024 {
            if !pixels.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_gaze_pixels(pixels) };
            }
            if !source_id.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_string(source_id) };
            }
            return Err(MacCaptureError::Native(
                "native gaze frame has invalid bounded pixel storage".into(),
            ));
        }
        let pixels_vec = unsafe { std::slice::from_raw_parts(pixels, pixel_count).to_vec() };
        unsafe { ffi::proctoring_macos_capture_free_gaze_pixels(pixels) };
        let source_id = take_native_string(source_id)?;
        Ok(Some(MacLiveFrame {
            source_id,
            timestamp_nanoseconds: timestamp_ns,
            width,
            height,
            bytes_per_row,
            dropped_before,
            pixels: pixels_vec,
        }))
    }

    /// Poll one downsampled display sample for native OCR. The Swift capture
    /// callback has already reduced it to at most 2.1 MP before allocation.
    pub fn next_ocr_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<MacLiveFrame>, MacCaptureError> {
        let mut source_id = ptr::null_mut();
        let mut timestamp_ns = 0;
        let mut width = 0;
        let mut height = 0;
        let mut bytes_per_row = 0;
        let mut dropped_before = 0;
        let mut pixels = ptr::null_mut();
        let mut pixel_count = 0_usize;
        let status = unsafe {
            ffi::proctoring_macos_capture_next_ocr_frame(
                self.handle.as_ptr(),
                timeout_ms,
                &mut source_id,
                &mut timestamp_ns,
                &mut width,
                &mut height,
                &mut bytes_per_row,
                &mut dropped_before,
                &mut pixels,
                &mut pixel_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native OCR frame queue failed".into(),
            ));
        }
        if pixel_count > 16 * 1024 * 1024
            || (pixel_count == 0 && !pixels.is_null())
            || (pixel_count > 0 && pixels.is_null())
        {
            if !pixels.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_ocr_pixels(pixels) };
            }
            if !source_id.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_string(source_id) };
            }
            return Err(MacCaptureError::Native(
                "native OCR frame has invalid bounded pixel storage".into(),
            ));
        }
        let pixels_vec = if pixel_count == 0 {
            Vec::new()
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(pixels, pixel_count).to_vec() };
            unsafe { ffi::proctoring_macos_capture_free_ocr_pixels(pixels) };
            bytes
        };
        let source_id = take_native_string(source_id)?;
        Ok(Some(MacLiveFrame {
            source_id,
            timestamp_nanoseconds: timestamp_ns,
            width,
            height,
            bytes_per_row,
            dropped_before,
            pixels: pixels_vec,
        }))
    }

    /// Poll one frame from the native latest-frame-wins queue. Pixel storage is
    /// copied into Rust and the native allocation is freed before returning.
    pub fn next_live_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<MacLiveFrame>, MacCaptureError> {
        let mut source_id = ptr::null_mut();
        let mut timestamp_ns = 0;
        let mut width = 0;
        let mut height = 0;
        let mut bytes_per_row = 0;
        let mut dropped_before = 0;
        let mut pixels = ptr::null_mut();
        let mut pixel_count = 0_usize;
        let status = unsafe {
            ffi::proctoring_macos_capture_next_live_frame(
                self.handle.as_ptr(),
                timeout_ms,
                &mut source_id,
                &mut timestamp_ns,
                &mut width,
                &mut height,
                &mut bytes_per_row,
                &mut dropped_before,
                &mut pixels,
                &mut pixel_count,
            )
        };
        if status == 0 {
            return Ok(None);
        }
        if status != 1 {
            return Err(MacCaptureError::Native(
                "native live-frame queue failed".into(),
            ));
        }
        if pixels.is_null() || pixel_count == 0 || pixel_count > 64 * 1024 * 1024 {
            if !pixels.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_live_pixels(pixels) };
            }
            if !source_id.is_null() {
                unsafe { ffi::proctoring_macos_capture_free_string(source_id) };
            }
            return Err(MacCaptureError::Native(
                "native live frame has invalid bounded pixel storage".into(),
            ));
        }
        let pixels_vec = unsafe { std::slice::from_raw_parts(pixels, pixel_count).to_vec() };
        unsafe { ffi::proctoring_macos_capture_free_live_pixels(pixels) };
        let source_id = take_native_string(source_id)?;
        Ok(Some(MacLiveFrame {
            source_id,
            timestamp_nanoseconds: timestamp_ns,
            width,
            height,
            bytes_per_row,
            dropped_before,
            pixels: pixels_vec,
        }))
    }

    /// Stop and finalize active segments. A successful return means native
    /// finalization completed; storage confirmation remains a separate server
    /// operation and is intentionally outside this adapter.
    pub fn stop(&mut self) -> Result<(), MacCaptureError> {
        if self.stopped {
            return Ok(());
        }
        self.set_live_frames_enabled(false)?;
        self.set_live_audio_enabled(false)?;
        self.set_live_system_audio_enabled(false)?;
        self.set_live_camera_enabled(false)?;
        self.set_gaze_analysis_enabled(false, 5_000)?;
        let mut error = ptr::null_mut();
        // SAFETY: handle is owned by self and the out-pointer is valid.
        let status =
            unsafe { ffi::proctoring_macos_capture_stop(self.handle.as_ptr(), &mut error) };
        check_status(status, error, "capture stop/finalize failed")?;
        self.stopped = true;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
struct ReviewerFeed {
    live: crate::reviewer_live::ReviewerLive,
    recording_id: String,
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn reviewer_subscribed(context: *const c_void, source: *const c_char) -> bool {
    let feed = unsafe { &*context.cast::<ReviewerFeed>() };
    let Ok(source) = unsafe { CStr::from_ptr(source) }.to_str() else {
        return false;
    };
    feed.live.subscribed(&feed.recording_id, source)
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn reviewer_video(
    context: *const c_void,
    source: *const c_char,
    width: u32,
    height: u32,
    stride: u32,
    pixels: *const u8,
    size: usize,
) {
    if size == 0 || size > 64 * 1024 * 1024 {
        return;
    }
    // Swift supplies live pointers for this synchronous callback.
    let feed = unsafe { &*context.cast::<ReviewerFeed>() };
    let Ok(source) = unsafe { CStr::from_ptr(source) }.to_str() else {
        return;
    };
    let pixels = unsafe { std::slice::from_raw_parts(pixels, size) };
    feed.live.video(
        &feed.recording_id,
        source,
        crate::recording_preview::VideoView {
            width,
            height,
            stride: stride as usize,
            format: "BGRA",
            pixels,
        },
    );
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn reviewer_audio(
    context: *const c_void,
    source: *const c_char,
    timestamp: u64,
    rate: u32,
    channels: u16,
    bits: u16,
    align: u32,
    floating: bool,
    bytes: *const u8,
    size: usize,
) {
    use proctoring_client_core::live_audio::PcmSampleFormat;
    if size == 0 || size > 4 * 1024 * 1024 {
        return;
    }
    let feed = unsafe { &*context.cast::<ReviewerFeed>() };
    let Ok(source) = unsafe { CStr::from_ptr(source) }.to_str() else {
        return;
    };
    let bytes = unsafe { std::slice::from_raw_parts(bytes, size) };
    feed.live.audio(
        &feed.recording_id,
        source,
        timestamp,
        rate,
        channels,
        bits,
        if floating {
            PcmSampleFormat::Float
        } else {
            PcmSampleFormat::Integer
        },
        align,
        bytes,
    );
}

#[cfg(target_os = "macos")]
impl Drop for MacCaptureEngine {
    fn drop(&mut self) {
        // A best-effort stop before release; callers should use stop() and
        // drain resulting events explicitly before dropping the engine.
        if !self.stopped {
            let _ = self.stop();
        }
        // SAFETY: this object uniquely owns the opaque native handle.
        unsafe { ffi::proctoring_macos_capture_destroy(self.handle.as_ptr()) };
    }
}

#[cfg(not(target_os = "macos"))]
pub struct MacCaptureEngine;

#[cfg(not(target_os = "macos"))]
impl MacCaptureEngine {
    /// Reads only Launch Services application executable basenames. This
    /// public API omits background/non-GUI processes, so results are partial.
    pub fn process_snapshot() -> Result<MacProcessSnapshot, MacCaptureError> {
        let mut result = ptr::null_mut();
        let mut error = ptr::null_mut();
        // SAFETY: both output pointers are valid for the duration of the call.
        let status = unsafe { ffi::proctoring_macos_process_snapshot(&mut result, &mut error) };
        if status != 0 {
            return Err(native_error(error, "process snapshot failed"));
        }
        let json = take_native_string(result)?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn enumerate_sources() -> Result<Vec<MacSource>, MacCaptureError> {
        Err(MacCaptureError::UnsupportedPlatform)
    }
}

#[cfg(target_os = "macos")]
fn check_status(status: c_int, error: *mut c_char, fallback: &str) -> Result<(), MacCaptureError> {
    if status == 0 {
        if !error.is_null() {
            // Avoid leaking an unexpected error string on successful calls.
            drop(take_native_string(error)?);
        }
        Ok(())
    } else {
        Err(native_error(error, fallback))
    }
}

#[cfg(target_os = "macos")]
fn native_error(error: *mut c_char, fallback: &str) -> MacCaptureError {
    let message = take_native_string(error).unwrap_or_else(|_| fallback.to_owned());
    MacCaptureError::Native(message)
}

#[cfg(target_os = "macos")]
fn take_native_string(value: *mut c_char) -> Result<String, MacCaptureError> {
    if value.is_null() {
        return Err(MacCaptureError::Native(
            "native shim returned a null string".into(),
        ));
    }
    // SAFETY: the ABI contract requires a valid NUL-terminated UTF-8 string
    // allocated by the shim and released by its matching free function.
    let parsed = unsafe { CStr::from_ptr(value) }
        .to_str()
        .map(str::to_owned)
        .map_err(|error| {
            MacCaptureError::Native(format!("native shim returned invalid UTF-8: {error}"))
        });
    unsafe { ffi::proctoring_macos_capture_free_string(value) };
    parsed
}
