//! On-demand, local-only thumbnails from the recorder's existing video input.

use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::jpeg::JpegEncoder, ExtendedColorType};
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

#[cfg(any(target_os = "windows", target_os = "linux", test))]
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_SOURCES: usize = 32;

#[derive(Clone)]
pub(crate) enum Sample {
    Video(Arc<Thumbnail>),
    Audio(f32),
}

pub(crate) struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum PreviewFrame {
    Video { source_id: String, image: String },
    Audio { source_id: String, level: f32 },
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
const MAX_EDGE: u32 = 384;
#[cfg(any(target_os = "windows", target_os = "linux", test))]
const PREVIEW_INTERVAL: Duration = Duration::from_millis(300);
#[cfg(any(target_os = "windows", target_os = "linux", test))]
const PREVIEW_EXPIRY: Duration = Duration::from_millis(1800);

#[cfg(any(target_os = "windows", target_os = "linux", test))]
#[derive(Clone, Default)]
pub(crate) struct PreviewBuffer(Arc<Mutex<HashMap<String, PreviewRequest>>>);

#[cfg(any(target_os = "windows", target_os = "linux", test))]
struct PreviewRequest {
    recording: String,
    lease: Arc<()>,
    requested: Instant,
    latest: Option<(Instant, Sample)>,
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
impl PreviewBuffer {
    pub fn submit(&self, recording: &str, source: &str, frame: VideoView<'_>) {
        self.offer(recording, source, PREVIEW_INTERVAL, || {
            frame
                .thumbnail()
                .map(|thumb| Sample::Video(Arc::new(thumb)))
        });
    }

    pub fn submit_audio(&self, recording: &str, source: &str, level: impl FnOnce() -> f32) {
        self.offer(recording, source, Duration::ZERO, || {
            Some(Sample::Audio(level().clamp(0.0, 1.0)))
        });
    }

    fn offer(
        &self,
        recording: &str,
        source: &str,
        interval: Duration,
        sample: impl FnOnce() -> Option<Sample>,
    ) {
        let now = Instant::now();
        let lease = {
            let Ok(slots) = self.0.try_lock() else { return };
            let Some(request) = slots.get(source) else {
                return;
            };
            if request.recording != recording
                || now.duration_since(request.requested) >= PREVIEW_EXPIRY
                || request
                    .latest
                    .as_ref()
                    .is_some_and(|(stamp, _)| now.duration_since(*stamp) < interval)
            {
                return;
            }
            request.lease.clone()
        };
        let Some(mut value) = sample() else { return };
        if let Ok(mut slots) = self.0.try_lock() {
            if let Some(request) = slots.get_mut(source) {
                if Arc::ptr_eq(&request.lease, &lease) {
                    if let (Sample::Audio(level), Some((stamp, Sample::Audio(previous)))) =
                        (&mut value, &request.latest)
                    {
                        let elapsed = now.saturating_duration_since(*stamp).as_secs_f32();
                        *level = level.max(previous * (-6.0 * elapsed).exp());
                    }
                    request.latest = Some((now, value));
                }
            }
        }
    }

    fn request(
        &self,
        recording: &str,
        sources: &[String],
    ) -> Result<Vec<(String, Sample)>, String> {
        let now = Instant::now();
        let mut slots = self
            .0
            .lock()
            .map_err(|_| "Recording preview is unavailable.")?;
        slots.retain(|_, request| {
            request.recording == recording && now.duration_since(request.requested) < PREVIEW_EXPIRY
        });
        let mut samples = Vec::new();
        for source in sources {
            if !slots.contains_key(source) && slots.len() >= MAX_SOURCES {
                continue;
            }
            let request = slots
                .entry(source.clone())
                .or_insert_with(|| PreviewRequest {
                    recording: recording.to_owned(),
                    lease: Arc::new(()),
                    requested: now,
                    latest: None,
                });
            request.requested = now;
            if let Some((stamp, sample)) = &request.latest {
                if now.duration_since(*stamp) < PREVIEW_EXPIRY {
                    samples.push((source.clone(), sample.clone()));
                }
            }
        }
        Ok(samples)
    }

    pub fn clear(&self, recording: &str) {
        if let Ok(mut slots) = self.0.lock() {
            slots.retain(|_, request| request.recording != recording);
        }
    }
}

pub(crate) struct VideoView<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: &'a str,
    pub pixels: &'a [u8],
}

impl VideoView<'_> {
    #[cfg(any(target_os = "windows", target_os = "linux", test))]
    fn thumbnail(self) -> Option<Thumbnail> {
        self.resize(MAX_EDGE)
    }

    pub(crate) fn resize(self, max_edge: u32) -> Option<Thumbnail> {
        let (channels, rgb_order) = match self.format.to_ascii_lowercase().as_str() {
            "bgra" | "bgra8" | "bgrx" => (4, false),
            "rgba" | "rgba8" | "rgbx" => (4, true),
            "bgr" | "bgr24" => (3, false),
            "rgb" | "rgb24" => (3, true),
            _ => return None,
        };
        if self.width == 0
            || self.height == 0
            || self.stride < (self.width as usize).checked_mul(channels)?
            || self.pixels.len() < self.stride.checked_mul(self.height as usize)?
        {
            return None;
        }
        let scale = u64::from(self.width.max(self.height).max(max_edge));
        let width = (u64::from(self.width) * u64::from(max_edge) / scale).max(1) as u32;
        let height = (u64::from(self.height) * u64::from(max_edge) / scale).max(1) as u32;
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        let columns: Vec<_> = (0..width)
            .map(|x| (u64::from(x) * u64::from(self.width) / u64::from(width)) as usize * channels)
            .collect();
        for y in 0..height {
            let row =
                (u64::from(y) * u64::from(self.height) / u64::from(height)) as usize * self.stride;
            for column in &columns {
                let index = row + column;
                let pixel = &self.pixels[index..index + 3];
                if rgb_order {
                    rgb.extend_from_slice(pixel);
                } else {
                    rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                }
            }
        }
        Some(Thumbnail { width, height, rgb })
    }
}

fn encode(frame: &Thumbnail, source_id: String) -> Result<PreviewFrame, String> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 73)
        .encode(
            &frame.rgb,
            frame.width,
            frame.height,
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| "Could not render the video preview.".to_owned())?;
    Ok(PreviewFrame::Video {
        source_id,
        image: format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)),
    })
}

fn recording_sources(app: &AppHandle, recording: &str) -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let status = app
            .state::<crate::macos_capture_runtime::MacCaptureState>()
            .status()?;
        Ok(
            if status.state == "recording" && status.recording_id.as_deref() == Some(recording) {
                status.source_ids
            } else {
                Vec::new()
            },
        )
    }
    #[cfg(target_os = "linux")]
    {
        let recorder = crate::linux_capture::linux_recording_status(app.state())?;
        if recorder.state != "recording" || recorder.recording_id.as_deref() != Some(recording) {
            return Ok(Vec::new());
        }
        let status = crate::linux_capture::linux_capture_status(app.state())?;
        Ok(status
            .display_streams
            .into_iter()
            .map(|source| source.source_id)
            .chain(status.cameras.into_iter().map(|source| source.source_id))
            .chain(
                status
                    .active_audio
                    .into_iter()
                    .map(|source| source.source_id),
            )
            .collect())
    }
    #[cfg(target_os = "windows")]
    {
        let status = crate::windows_capture::windows_recording_status(app.state())?;
        Ok(
            if status.state == "recording" && status.recording_id.as_deref() == Some(recording) {
                status
                    .display_ids
                    .into_iter()
                    .chain(status.cameras.into_iter().map(|source| source.source_id))
                    .chain(
                        status
                            .microphones
                            .into_iter()
                            .map(|source| source.source_id),
                    )
                    .collect()
            } else {
                Vec::new()
            },
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (app, recording);
        Ok(Vec::new())
    }
}

#[tauri::command]
pub(crate) async fn read_recording_preview(
    app: AppHandle,
    recording_id: String,
) -> Result<Vec<PreviewFrame>, String> {
    if Uuid::parse_str(&recording_id).is_err() {
        return Err("The preview recording identifier is invalid.".into());
    }
    let sources = recording_sources(&app, &recording_id)?;
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    if sources.len() > MAX_SOURCES {
        return Err("The preview source limit was exceeded.".into());
    }
    #[cfg(target_os = "macos")]
    let samples = app
        .state::<crate::macos_capture_runtime::MacCaptureState>()
        .preview(recording_id.clone(), sources.clone())
        .await?;
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    let samples = app
        .state::<crate::DesktopState>()
        .preview
        .request(&recording_id, &sources)?;
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let samples: Vec<(String, Sample)> = Vec::new();

    let frames = tauri::async_runtime::spawn_blocking(move || {
        samples
            .into_iter()
            .map(|(source_id, sample)| match sample {
                Sample::Video(frame) => encode(&frame, source_id),
                Sample::Audio(level) => Ok(PreviewFrame::Audio { source_id, level }),
            })
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|_| "The recording preview renderer is unavailable.".to_owned())??;
    Ok(if recording_sources(&app, &recording_id)? == sources {
        frames
    } else {
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bgr_pixel() -> VideoView<'static> {
        VideoView {
            width: 1,
            height: 1,
            stride: 8,
            format: "BGRA8",
            pixels: &[1, 2, 3, 0, 0, 0, 0, 0],
        }
    }

    #[test]
    fn retains_each_requested_source_independently() {
        let preview = PreviewBuffer::default();
        let sources = [
            "display:1".to_owned(),
            "camera:2".to_owned(),
            "microphone:3".to_owned(),
        ];
        assert!(preview.request("active", &sources).unwrap().is_empty());
        preview.submit("old", "display:1", bgr_pixel());
        preview.submit("active", "display:2", bgr_pixel());
        assert!(preview.request("active", &sources).unwrap().is_empty());

        preview.submit("active", "display:1", bgr_pixel());
        preview.submit("active", "camera:2", bgr_pixel());
        preview.submit_audio("active", "microphone:3", || 0.75);
        let samples = preview.request("active", &sources).unwrap();
        assert_eq!(
            samples.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            sources.iter().collect::<Vec<_>>()
        );
        let Sample::Video(frame) = &samples[0].1 else {
            panic!("expected video")
        };
        assert_eq!(frame.rgb, [3, 2, 1]);
        assert!(matches!(&samples[2].1, Sample::Audio(level) if *level == 0.75));
        preview.clear("active");
        assert!(preview.request("active", &sources).unwrap().is_empty());
    }

    #[test]
    fn stale_video_disappears_when_the_recorder_stops_delivering_frames() {
        let preview = PreviewBuffer::default();
        let sources = ["display:1".to_owned()];
        preview.request("active", &sources).unwrap();
        preview.submit("active", "display:1", bgr_pixel());
        let mut slots = preview.0.lock().unwrap();
        let (stamp, _) = slots.get_mut("display:1").unwrap().latest.as_mut().unwrap();
        *stamp = Instant::now() - PREVIEW_EXPIRY;
        drop(slots);
        assert!(preview.request("active", &sources).unwrap().is_empty());
    }

    #[test]
    fn clamps_size_and_rejects_an_invalid_stride() {
        let frame = VideoView {
            width: 1280,
            height: 1,
            stride: 1280 * 3,
            format: "rgb",
            pixels: &[0; 1280 * 3],
        };
        assert_eq!(frame.thumbnail().unwrap().width, MAX_EDGE);
        let rgba = VideoView {
            format: "Rgba8",
            ..bgr_pixel()
        };
        assert_eq!(rgba.thumbnail().unwrap().rgb, [1, 2, 3]);
        assert!(VideoView {
            stride: 2,
            ..bgr_pixel()
        }
        .thumbnail()
        .is_none());
    }
}
