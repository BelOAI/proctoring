//! Bounded, best-effort OCR sampling for Linux display frames.
//!
//! The capture thread performs cadence and metadata checks, copies at most one
//! bounded sample into a one-frame queue, and never waits for analysis. The
//! dedicated worker handles Tesseract discovery, conversion, inference, and
//! journal writes.

use proctoring_analysis_runtime::ocr::{
    discover_or_unavailable, rgb_frame_to_ppm, NativeOcrBackend, OcrAvailability, OcrOutput,
    OcrRequest, OcrStatus,
};
use proctoring_client_core::Journal;
use proctoring_linux_capture::VideoFrame;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SAMPLE_INTERVAL_NS: u64 = Duration::from_secs(10).as_nanos() as u64;
const OCR_QUEUE_CAPACITY: usize = 1;
const MAX_SAMPLED_PIXELS: u64 = 2_100_000;
const MAX_OVERLOAD_SOURCES: usize = 8;

#[derive(Clone, Copy)]
struct DroppedSample {
    count: u64,
    captured_at_ms: i64,
    timeline_offset_ns: u64,
}

struct OcrFrame {
    source_id: String,
    timeline_offset_ns: u64,
    captured_at_ms: i64,
    width: u32,
    height: u32,
    row_stride: usize,
    pixel_format: String,
    pixels: Vec<u8>,
}

enum OcrJob {
    Frame(OcrFrame),
    Invalid {
        source_id: String,
        timeline_offset_ns: u64,
        captured_at_ms: i64,
        reason: String,
    },
}

pub struct LinuxOcrSampler {
    sender: Option<mpsc::SyncSender<OcrJob>>,
    worker: Option<JoinHandle<()>>,
    last_sample_ns: HashMap<String, u64>,
    slot_occupied: Arc<AtomicBool>,
    dropped_samples: Arc<Mutex<HashMap<String, DroppedSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl LinuxOcrSampler {
    pub fn start(session_id: Uuid, journal: Arc<Mutex<Journal>>) -> Self {
        let (sender, receiver) = mpsc::sync_channel(OCR_QUEUE_CAPACITY);
        let slot_occupied = Arc::new(AtomicBool::new(false));
        let slot_for_worker = Arc::clone(&slot_occupied);
        let dropped_samples = Arc::new(Mutex::new(HashMap::new()));
        let dropped_for_worker = Arc::clone(&dropped_samples);
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_for_worker = Arc::clone(&errors);
        let worker = thread::Builder::new()
            .name("proctoring-linux-ocr".into())
            .spawn(move || {
                run_worker(
                    session_id,
                    journal,
                    receiver,
                    slot_for_worker,
                    dropped_for_worker,
                    errors_for_worker,
                )
            });
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(error) => {
                record_worker_error(&errors, format!("could not start OCR worker: {error}"));
                None
            }
        };
        Self {
            sender: worker.as_ref().map(|_| sender),
            worker,
            last_sample_ns: HashMap::new(),
            slot_occupied,
            dropped_samples,
            errors,
        }
    }

    /// Sample at most one frame per source every ten seconds. `try_send` and
    /// the one-item channel ensure overload never back-pressures capture.
    pub fn submit(&mut self, frame: &VideoFrame) {
        if !crate::analysis_budget::screen() {
            return;
        }
        self.enqueue(frame);
    }

    fn enqueue(&mut self, frame: &VideoFrame) {
        let Some(sender) = self.sender.as_ref() else {
            return;
        };
        if frame.source_id.is_empty() || frame.timestamp_ns == 0 {
            return;
        }
        if self
            .last_sample_ns
            .get(&frame.source_id)
            .is_some_and(|last| frame.timestamp_ns.saturating_sub(*last) < SAMPLE_INTERVAL_NS)
        {
            return;
        }
        self.last_sample_ns
            .insert(frame.source_id.clone(), frame.timestamp_ns);

        let captured_at_ms = wall_clock_ms();
        if self
            .slot_occupied
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            record_dropped_sample(
                &self.dropped_samples,
                &frame.source_id,
                captured_at_ms,
                frame.timestamp_ns,
            );
            return;
        }
        let job = match frame_metadata_error(frame) {
            Some(reason) => OcrJob::Invalid {
                source_id: frame.source_id.clone(),
                timeline_offset_ns: frame.timestamp_ns,
                captured_at_ms,
                reason,
            },
            None => OcrJob::Frame(OcrFrame {
                source_id: frame.source_id.clone(),
                timeline_offset_ns: frame.timestamp_ns,
                captured_at_ms,
                width: frame.width,
                height: frame.height,
                row_stride: frame.row_stride as usize,
                pixel_format: frame.pixel_format.clone(),
                pixels: frame.pixels[..(frame.row_stride as usize * frame.height as usize)]
                    .to_vec(),
            }),
        };
        // A full queue means this best-effort analysis sample is dropped. Do
        // not wait for OCR or take a journal lock on the capture thread.
        match sender.try_send(job) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(job)) => {
                self.slot_occupied.store(false, Ordering::Release);
                let (source_id, captured_at_ms, timeline_offset_ns) = job_metadata(&job);
                record_dropped_sample(
                    &self.dropped_samples,
                    source_id,
                    captured_at_ms,
                    timeline_offset_ns,
                );
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.slot_occupied.store(false, Ordering::Release);
            }
        }
    }

    pub fn finish(&mut self) -> Vec<String> {
        self.sender.take();
        // The slot gate allows only one outstanding image, so shutdown waits
        // at most for one inference (bounded to 15 seconds) and persists its
        // result before session completion can upload the final event cursor.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                record_worker_error(&self.errors, "OCR worker panicked".into());
            }
        }
        self.errors
            .lock()
            .map(|mut errors| std::mem::take(&mut *errors))
            .unwrap_or_default()
    }
}

impl Drop for LinuxOcrSampler {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn frame_metadata_error(frame: &VideoFrame) -> Option<String> {
    let pixels = u64::from(frame.width).saturating_mul(u64::from(frame.height));
    if frame.width == 0 || frame.height == 0 || pixels > MAX_SAMPLED_PIXELS {
        return Some("OCR sample exceeds the 2.1-megapixel frame bound".into());
    }
    let channels = match frame.pixel_format.to_ascii_lowercase().as_str() {
        "bgra" | "bgrx" | "bgr_4" | "rgba" | "rgbx" | "rgb_4" => 4usize,
        "bgr" | "bgr24" | "rgb" | "rgb24" => 3usize,
        _ => {
            return Some(format!(
                "unsupported OCR frame pixel format {}",
                frame.pixel_format
            ));
        }
    };
    let Some(row_bytes) = (frame.width as usize).checked_mul(channels) else {
        return Some("OCR frame row size overflowed".into());
    };
    let Ok(row_stride) = usize::try_from(frame.row_stride) else {
        return Some("OCR frame row stride is invalid".into());
    };
    if row_stride < row_bytes {
        return Some("OCR frame row stride is shorter than its pixels".into());
    }
    let Some(needed) = row_stride.checked_mul(frame.height as usize) else {
        return Some("OCR frame size overflowed".into());
    };
    if needed > 16 * 1024 * 1024 {
        return Some("OCR frame pixel buffer exceeds the 16-MiB bound".into());
    }
    if frame.pixels.len() < needed {
        return Some("OCR frame pixel buffer is truncated".into());
    }
    None
}

fn run_worker(
    session_id: Uuid,
    journal: Arc<Mutex<Journal>>,
    receiver: mpsc::Receiver<OcrJob>,
    slot_occupied: Arc<AtomicBool>,
    dropped_samples: Arc<Mutex<HashMap<String, DroppedSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
) {
    let mut backend_cache = None;
    while let Ok(job) = receiver.recv() {
        for error in append_dropped_events(&journal, session_id, &dropped_samples) {
            record_worker_error(&errors, error);
        }
        if !crate::analysis_budget::screen() {
            backend_cache = None;
            slot_occupied.store(false, Ordering::Release);
            continue;
        }
        let backend =
            &**backend_cache.get_or_insert_with(|| discover_or_unavailable(&["eng", "rus", "bel"]));
        let (output, timeline_offset_ns) = match job {
            OcrJob::Invalid {
                source_id,
                timeline_offset_ns,
                captured_at_ms,
                reason,
            } => (
                failed_output(backend, &source_id, captured_at_ms, reason),
                timeline_offset_ns,
            ),
            OcrJob::Frame(frame) => (
                match backend.availability() {
                    OcrAvailability::Unavailable(_) => backend.recognize(OcrRequest {
                        source_id: &frame.source_id,
                        captured_at_ms: frame.captured_at_ms,
                        image: &[],
                    }),
                    OcrAvailability::Available => match rgb_frame_to_ppm(
                        frame.width,
                        frame.height,
                        frame.row_stride,
                        &frame.pixel_format,
                        &frame.pixels,
                    ) {
                        Ok(image) => backend.recognize(OcrRequest {
                            source_id: &frame.source_id,
                            captured_at_ms: frame.captured_at_ms,
                            image: &image,
                        }),
                        Err(reason) => {
                            failed_output(backend, &frame.source_id, frame.captured_at_ms, reason)
                        }
                    },
                },
                frame.timeline_offset_ns,
            ),
        };
        if let Err(error) = append_result(&journal, session_id, timeline_offset_ns, output) {
            record_worker_error(&errors, error);
        }
        slot_occupied.store(false, Ordering::Release);
    }
    for error in append_dropped_events(&journal, session_id, &dropped_samples) {
        record_worker_error(&errors, error);
    }
}

fn record_worker_error(errors: &Arc<Mutex<Vec<String>>>, error: String) {
    if let Ok(mut errors) = errors.lock() {
        if errors.len() < 16 {
            errors.push(error);
        }
    }
}

fn job_metadata(job: &OcrJob) -> (&str, i64, u64) {
    match job {
        OcrJob::Frame(frame) => (
            &frame.source_id,
            frame.captured_at_ms,
            frame.timeline_offset_ns,
        ),
        OcrJob::Invalid {
            source_id,
            captured_at_ms,
            timeline_offset_ns,
            ..
        } => (source_id, *captured_at_ms, *timeline_offset_ns),
    }
}

fn record_dropped_sample(
    dropped_samples: &Arc<Mutex<HashMap<String, DroppedSample>>>,
    source_id: &str,
    captured_at_ms: i64,
    timeline_offset_ns: u64,
) {
    if let Ok(mut dropped) = dropped_samples.lock() {
        if !dropped.contains_key(source_id) && dropped.len() >= MAX_OVERLOAD_SOURCES {
            return;
        }
        let entry = dropped
            .entry(source_id.to_owned())
            .or_insert(DroppedSample {
                count: 0,
                captured_at_ms,
                timeline_offset_ns,
            });
        entry.count = entry.count.saturating_add(1);
        entry.captured_at_ms = captured_at_ms;
        entry.timeline_offset_ns = timeline_offset_ns;
    }
}

fn append_dropped_events(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    dropped_samples: &Arc<Mutex<HashMap<String, DroppedSample>>>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut pending = dropped_samples
        .lock()
        .map(|mut dropped| std::mem::take(&mut *dropped))
        .unwrap_or_default();
    let mut pending = pending.drain().collect::<Vec<_>>();
    pending.sort_by_key(|(_, dropped)| dropped.timeline_offset_ns);
    for (source_id, dropped) in pending {
        let payload = serde_json::json!({
            "sourceId": source_id,
            "droppedSamples": dropped.count,
            "capturedAtMs": dropped.captured_at_ms,
            "timelineOffsetNs": dropped.timeline_offset_ns,
            "reason": "bounded OCR queue was full",
        });
        let encoded = match serde_json::to_vec(&payload) {
            Ok(encoded) => encoded,
            Err(error) => {
                errors.push(format!("could not encode OCR overload event: {error}"));
                continue;
            }
        };
        let result = journal
            .lock()
            .map_err(|_| "local journal lock unavailable".to_owned())
            .and_then(|mut journal| {
                journal
                    .append_event_next(
                        session_id,
                        "analysis.ocr_overload",
                        (dropped.timeline_offset_ns / 1_000_000)
                            .min(i64::MAX as u64)
                            .saturating_add(1) as i64,
                        &encoded,
                    )
                    .map_err(|error| format!("could not append OCR overload event: {error}"))
            });
        if let Err(error) = result {
            errors.push(error);
        }
    }
    errors
}

fn failed_output(
    backend: &dyn NativeOcrBackend,
    source_id: &str,
    captured_at_ms: i64,
    reason: String,
) -> OcrOutput {
    let mut output = backend.recognize(OcrRequest {
        source_id,
        captured_at_ms,
        image: &[],
    });
    if output.status != OcrStatus::Unavailable {
        output.status = OcrStatus::Failed;
        output.reason = Some(reason);
    }
    output
}

fn append_result(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ns: u64,
    output: OcrOutput,
) -> Result<(), String> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct OcrEventPayload {
        timeline_offset_ns: u64,
        result: OcrOutput,
    }
    let occurred_at_ms = (timeline_offset_ns / 1_000_000)
        .min(i64::MAX as u64)
        .saturating_add(1) as i64;
    let payload = serde_json::to_vec(&OcrEventPayload {
        timeline_offset_ns,
        result: output,
    })
    .map_err(|error| error.to_string())?;
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(session_id, "analysis.ocr", occurred_at_ms, &payload)
        .map(|_| ())
        .map_err(|error| format!("could not append native OCR event: {error}"))
}

fn wall_clock_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(1)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(timestamp_ns: u64) -> VideoFrame {
        VideoFrame {
            source_id: "display:1".into(),
            timestamp_ns,
            width: 1,
            height: 1,
            row_stride: 4,
            pixel_format: "Bgra".into(),
            pixels: vec![0, 0, 0, 255],
            dropped_before: 0,
        }
    }

    #[test]
    fn frame_admission_rejects_unsupported_and_oversized_samples() {
        let mut unsupported = frame(1_000_000_000);
        unsupported.pixel_format = "NV12".into();
        assert!(frame_metadata_error(&unsupported)
            .unwrap()
            .contains("unsupported"));

        let mut oversized = frame(1_000_000_000);
        oversized.width = 4096;
        oversized.height = 2160;
        assert!(frame_metadata_error(&oversized)
            .unwrap()
            .contains("2.1-megapixel"));
    }

    #[test]
    fn sampler_rate_limits_per_source_without_waiting_for_analysis() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let slot_occupied = Arc::new(AtomicBool::new(false));
        let mut sampler = LinuxOcrSampler {
            sender: Some(sender),
            worker: None,
            last_sample_ns: HashMap::new(),
            slot_occupied: Arc::clone(&slot_occupied),
            dropped_samples: Arc::new(Mutex::new(HashMap::new())),
            errors: Arc::new(Mutex::new(Vec::new())),
        };
        sampler.enqueue(&frame(1_000_000_000));
        assert!(matches!(receiver.try_recv(), Ok(OcrJob::Frame(_))));
        slot_occupied.store(false, Ordering::Release);
        sampler.enqueue(&frame(5_000_000_000));
        assert!(receiver.try_recv().is_err());
        sampler.enqueue(&frame(12_000_000_000));
        assert!(matches!(receiver.try_recv(), Ok(OcrJob::Frame(_))));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn overload_metadata_is_separate_and_tracks_each_source_latest_sample() {
        let dropped = Arc::new(Mutex::new(HashMap::new()));
        record_dropped_sample(&dropped, "display:1", 1_000, 10_000);
        record_dropped_sample(&dropped, "display:2", 1_001, 20_000);
        record_dropped_sample(&dropped, "display:1", 1_010, 30_000);
        let recorded = dropped.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded["display:1"].count, 2);
        assert_eq!(recorded["display:1"].captured_at_ms, 1_010);
        assert_eq!(recorded["display:1"].timeline_offset_ns, 30_000);
    }
}
