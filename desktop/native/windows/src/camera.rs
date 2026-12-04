//! WinRT camera acquisition for an explicitly selected physical device.
//!
//! The event callback does bounded frame copying only. It never waits on the
//! downstream consumer; queue overflow is recorded and attached to a later
//! packet so the client can add a coverage gap.

use super::{CaptureError, CapturePacket, DropCounters, elapsed_ns};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;
use wasapi::initialize_mta;
use windows::{
    Devices::Enumeration::{
        DeviceAccessInformation, DeviceAccessStatus, DeviceClass, DeviceInformation,
    },
    Foundation::TypedEventHandler,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::{
        Capture::{
            Frames::{
                MediaFrameArrivedEventArgs, MediaFrameReader, MediaFrameReaderStartStatus,
                MediaFrameSourceKind,
            },
            MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference,
            StreamingCaptureMode,
        },
        MediaProperties::MediaEncodingSubtypes,
    },
    Storage::Streams::{Buffer, DataReader},
};

const MAX_CAMERA_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub(super) const CAMERA_SOURCE_ID: &str = "windows.camera.selected";
const WORKER_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDevice {
    /// Windows PnP device identifier. Keep this local; do not put it in logs or
    /// send it to the server as participant metadata.
    pub id: String,
    pub label: String,
}

#[derive(Debug, Error)]
pub enum CameraError {
    #[error("camera enumeration failed: {0}")]
    Enumeration(String),
    #[error("selected camera is not present: {0}")]
    DeviceNotFound(String),
    #[error("camera permission was denied by Windows privacy settings")]
    PermissionDenied,
    #[error("camera permission or initialization failed: {0}")]
    Initialization(String),
    #[error("camera frame reader failed: {0}")]
    Reader(String),
}

pub fn enumerate_cameras() -> Result<Vec<CameraDevice>, CameraError> {
    let worker = thread::Builder::new()
        .name("proctoring-camera-enumeration".into())
        .spawn(enumerate_cameras_mta)
        .map_err(|error| CameraError::Enumeration(error.to_string()))?;
    worker
        .join()
        .map_err(|_| CameraError::Enumeration("enumeration worker panicked".into()))?
}

fn enumerate_cameras_mta() -> Result<Vec<CameraDevice>, CameraError> {
    initialize_mta()
        .ok()
        .map_err(|error| CameraError::Enumeration(error.to_string()))?;
    let _com_apartment = super::ComApartment;
    let devices = DeviceInformation::FindAllAsyncDeviceClass(DeviceClass::VideoCapture)
        .map_err(|error| CameraError::Enumeration(error.to_string()))?
        .join()
        .map_err(|error| CameraError::Enumeration(error.to_string()))?;
    let mut cameras = Vec::with_capacity(devices.Size().unwrap_or_default() as usize);
    for index in 0..devices
        .Size()
        .map_err(|error| CameraError::Enumeration(error.to_string()))?
    {
        let device = devices
            .GetAt(index)
            .map_err(|error| CameraError::Enumeration(error.to_string()))?;
        cameras.push(CameraDevice {
            id: device
                .Id()
                .map_err(|error| CameraError::Enumeration(error.to_string()))?
                .to_string(),
            label: device
                .Name()
                .map_err(|error| CameraError::Enumeration(error.to_string()))?
                .to_string(),
        });
    }
    Ok(cameras)
}

pub(super) fn spawn_camera_worker(
    endpoint: super::InputEndpoint,
    sender: SyncSender<CapturePacket>,
    clock_origin: Instant,
    drops: Arc<DropCounters>,
    counter: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) -> Result<
    (
        thread::JoinHandle<()>,
        std::sync::mpsc::Receiver<Result<(), String>>,
    ),
    CaptureError,
> {
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("proctoring-winrt-camera".into())
        .spawn(move || {
            if let Err(error) = run_camera_capture(
                &endpoint,
                &sender,
                clock_origin,
                drops.clone(),
                counter,
                &stop,
                &ready,
            ) {
                let reason = error.to_string();
                let _ = ready.try_send(Err(reason.clone()));
                drops.record_source_failure(&endpoint.source_id, elapsed_ns(clock_origin), reason);
            }
        })
        .map_err(|error| {
            CaptureError::CameraCapture(format!("could not start camera worker: {error}"))
        })?;
    Ok((worker, started))
}

fn run_camera_capture(
    endpoint: &super::InputEndpoint,
    sender: &SyncSender<CapturePacket>,
    clock_origin: Instant,
    drops: Arc<DropCounters>,
    counter: Arc<AtomicU64>,
    stop: &AtomicBool,
    ready: &SyncSender<Result<(), String>>,
) -> Result<(), CameraError> {
    let device_id = endpoint.device_id.as_str();
    initialize_mta()
        .ok()
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    let _com_apartment = super::ComApartment;
    let device_exists = enumerate_cameras_mta()?
        .into_iter()
        .any(|device| device.id == device_id);
    if !device_exists {
        return Err(CameraError::DeviceNotFound(device_id.to_owned()));
    }
    let access = DeviceAccessInformation::CreateFromId(&device_id.into())
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    let access_status = access
        .CurrentStatus()
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    if matches!(
        access_status,
        DeviceAccessStatus::DeniedByUser | DeviceAccessStatus::DeniedBySystem
    ) {
        return Err(CameraError::PermissionDenied);
    }

    let settings = MediaCaptureInitializationSettings::new()
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    settings
        .SetStreamingCaptureMode(StreamingCaptureMode::Video)
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    settings
        .SetVideoDeviceId(&device_id.into())
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    settings
        .SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)
        .map_err(|error| CameraError::Initialization(error.to_string()))?;

    let capture =
        MediaCapture::new().map_err(|error| CameraError::Initialization(error.to_string()))?;
    capture
        .InitializeWithSettingsAsync(&settings)
        .map_err(|error| CameraError::Initialization(error.to_string()))?
        .join()
        .map_err(|error| CameraError::Initialization(error.to_string()))?;
    let source = find_video_source(&capture, device_id)?;
    let subtype =
        MediaEncodingSubtypes::Bgra8().map_err(|error| CameraError::Reader(error.to_string()))?;
    let reader = capture
        .CreateFrameReaderWithSubtypeAsync(&source, &subtype)
        .map_err(|error| CameraError::Reader(error.to_string()))?
        .join()
        .map_err(|error| CameraError::Reader(error.to_string()))?;
    let callback_sender = sender.clone();
    let callback_clock = clock_origin;
    let callback_drop_ref = drops.clone();
    let callback_source = endpoint.source_id.clone();
    let callback_failed = Arc::new(AtomicBool::new(false));
    let callback_failed_ref = callback_failed.clone();
    let callback =
        TypedEventHandler::<MediaFrameReader, MediaFrameArrivedEventArgs>::new(move |reader, _| {
            if callback_failed_ref.load(Ordering::Relaxed) {
                return Ok(());
            }
            let reader = reader.ok()?;
            match acquire_frame(
                reader,
                callback_clock,
                &callback_sender,
                &counter,
                &callback_source,
            ) {
                Ok(()) => Ok(()),
                Err(error) => {
                    callback_failed_ref.store(true, Ordering::Relaxed);
                    callback_drop_ref.record_source_failure(
                        &callback_source,
                        elapsed_ns(callback_clock),
                        error,
                    );
                    Ok(())
                }
            }
        });
    let event_token = reader
        .FrameArrived(&callback)
        .map_err(|error| CameraError::Reader(error.to_string()))?;
    let start_status = reader
        .StartAsync()
        .map_err(|error| CameraError::Reader(error.to_string()))?
        .join()
        .map_err(|error| CameraError::Reader(error.to_string()))?;
    if start_status != MediaFrameReaderStartStatus::Success {
        let _ = reader.RemoveFrameArrived(event_token);
        let _ = reader.Close();
        let _ = capture.Close();
        return Err(CameraError::Reader(format!(
            "camera reader start returned {start_status:?}"
        )));
    }
    let _ = sender.try_send(CapturePacket::SourceStarted {
        source_id: endpoint.source_id.clone(),
        timestamp_ns: elapsed_ns(clock_origin),
    });
    let _ = ready.try_send(Ok(()));
    while !stop.load(Ordering::Relaxed) && !callback_failed.load(Ordering::Relaxed) {
        thread::sleep(WORKER_POLL);
    }
    let _ = reader.StopAsync().and_then(|operation| operation.join());
    let _ = reader.RemoveFrameArrived(event_token);
    let _ = reader.Close();
    let _ = capture.Close();
    Ok(())
}

fn find_video_source(
    capture: &MediaCapture,
    device_id: &str,
) -> Result<windows::Media::Capture::Frames::MediaFrameSource, CameraError> {
    let frames = capture
        .FrameSources()
        .map_err(|error| CameraError::Reader(error.to_string()))?;
    let iterator = frames
        .First()
        .map_err(|error| CameraError::Reader(error.to_string()))?;
    while iterator
        .HasCurrent()
        .map_err(|error| CameraError::Reader(error.to_string()))?
    {
        let pair = iterator
            .Current()
            .map_err(|error| CameraError::Reader(error.to_string()))?;
        let source = pair
            .Value()
            .map_err(|error| CameraError::Reader(error.to_string()))?;
        let info = source
            .Info()
            .map_err(|error| CameraError::Reader(error.to_string()))?;
        let source_device = info
            .DeviceInformation()
            .and_then(|device| device.Id())
            .map_err(|error| CameraError::Reader(error.to_string()))?;
        if source_device.to_string() == device_id
            && info
                .SourceKind()
                .map_err(|error| CameraError::Reader(error.to_string()))?
                == MediaFrameSourceKind::Color
        {
            return Ok(source);
        }
        iterator
            .MoveNext()
            .map_err(|error| CameraError::Reader(error.to_string()))?;
    }
    Err(CameraError::DeviceNotFound(device_id.to_owned()))
}

fn acquire_frame(
    reader: &MediaFrameReader,
    clock_origin: Instant,
    sender: &SyncSender<CapturePacket>,
    drops: &AtomicU64,
    source_id: &str,
) -> Result<(), String> {
    let reference = reader
        .TryAcquireLatestFrame()
        .map_err(|error| error.to_string())?;
    let video = reference
        .VideoMediaFrame()
        .map_err(|error| error.to_string())?;
    let input = video.SoftwareBitmap().map_err(|error| error.to_string())?;
    let (width, height, row_pitch, size) = frame_layout(
        input.PixelWidth().map_err(|error| error.to_string())?,
        input.PixelHeight().map_err(|error| error.to_string())?,
    )?;
    let output = if input
        .BitmapPixelFormat()
        .map_err(|error| error.to_string())?
        == BitmapPixelFormat::Bgra8
    {
        input
    } else {
        SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, width as i32, height as i32)
            .and_then(|bitmap| {
                input.CopyTo(&bitmap)?;
                Ok(bitmap)
            })
            .map_err(|error| error.to_string())?
    };
    let buffer = Buffer::Create(size as u32).map_err(|error| error.to_string())?;
    buffer
        .SetLength(size as u32)
        .map_err(|error| error.to_string())?;
    output
        .CopyToBuffer(&buffer)
        .map_err(|error| error.to_string())?;
    let data = DataReader::FromBuffer(&buffer).map_err(|error| error.to_string())?;
    let mut pixels = vec![0; size];
    data.ReadBytes(&mut pixels)
        .map_err(|error| error.to_string())?;
    let dropped_before = drops.swap(0, Ordering::Relaxed);
    let packet = CapturePacket::CameraFrame {
        source_id: source_id.to_owned(),
        timestamp_ns: elapsed_ns(clock_origin),
        width,
        height,
        row_pitch,
        pixel_format: "BGRA8",
        pixels,
        dropped_before,
    };
    match sender.try_send(packet) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => {
            drops.fetch_add(dropped_before.saturating_add(1), Ordering::Relaxed);
            Ok(())
        }
        Err(TrySendError::Disconnected(_)) => Err("capture consumer disconnected".into()),
    }
}

fn frame_layout(width: i32, height: i32) -> Result<(u32, u32, u32, usize), &'static str> {
    let width = u32::try_from(width).map_err(|_| "camera frame has an invalid width")?;
    let height = u32::try_from(height).map_err(|_| "camera frame has an invalid height")?;
    if width == 0 || height == 0 {
        return Err("camera frame has empty dimensions");
    }
    let row_pitch = width.checked_mul(4).ok_or("camera row size overflow")?;
    let size = (row_pitch as usize)
        .checked_mul(height as usize)
        .filter(|size| *size <= MAX_CAMERA_FRAME_BYTES)
        .ok_or("camera frame exceeds the configured 32 MiB bound")?;
    Ok((width, height, row_pitch, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_dimensions_are_capped_before_allocation() {
        let (width, height, row_pitch, bytes) = frame_layout(1920, 1080).unwrap();
        assert_eq!((width, height, row_pitch), (1920, 1080, 7680));
        assert_eq!(bytes, 1920 * 1080 * 4);
        assert!(frame_layout(8192, 8192).is_err());
        assert!(frame_layout(0, 1).is_err());
        assert!(frame_layout(-1, 10).is_err());
    }
}
