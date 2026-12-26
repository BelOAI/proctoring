//! Bounded native OCR sampling for Windows display frames.
//!
//! The recording worker admits and downsamples frames into one pending slot
//! per display. One dedicated worker runs inference serially, so a burst across
//! four displays is preserved without unbounded memory or parallel OCR.

use proctoring_analysis_runtime::ocr::{
    discover_or_unavailable, rgb_frame_to_ppm, NativeOcrBackend, OcrAvailability, OcrOutput,
    OcrRequest, OcrStatus,
};
use proctoring_client_core::Journal;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SAMPLE_INTERVAL_NS: u64 = Duration::from_secs(10).as_nanos() as u64;
const MAX_SAMPLED_PIXELS: u64 = 2_100_000;
const MAX_SAMPLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DISPLAY_SOURCES: usize = 4;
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
    pixel_format: &'static str,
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

struct OcrQueueState {
    pending: HashMap<String, OcrJob>,
    reserved: HashSet<String>,
    closed: bool,
}

struct WorkerLifecycle(Arc<AtomicBool>);

impl Drop for WorkerLifecycle {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl OcrQueueState {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            reserved: HashSet::new(),
            closed: false,
        }
    }

    fn reserve(&mut self, source_id: &str) -> bool {
        if self.closed
            || self.pending.contains_key(source_id)
            || self.reserved.contains(source_id)
            || self.pending.len() + self.reserved.len() >= MAX_DISPLAY_SOURCES
        {
            return false;
        }
        self.reserved.insert(source_id.to_owned())
    }

    fn enqueue_reserved(&mut self, job: OcrJob) -> Result<(), OcrJob> {
        let (source_id, _, _) = job_metadata(&job);
        if self.closed || !self.reserved.remove(source_id) {
            return Err(job);
        }
        self.pending.insert(source_id.to_owned(), job);
        Ok(())
    }

    fn pop_next(&mut self) -> Option<OcrJob> {
        let next_source = self
            .pending
            .iter()
            .min_by_key(|(_, job)| job_metadata(job).2)
            .map(|(source_id, _)| source_id.clone())?;
        self.pending.remove(&next_source)
    }
}

pub(crate) struct WindowsOcrSampler {
    session_id: Uuid,
    journal: Arc<Mutex<Journal>>,
    queue: Arc<(Mutex<OcrQueueState>, Condvar)>,
    worker_alive: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    last_sample_ns: HashMap<String, u64>,
    dropped_samples: Arc<Mutex<HashMap<String, DroppedSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl WindowsOcrSampler {
    pub(crate) fn start(session_id: Uuid, journal: Arc<Mutex<Journal>>) -> Self {
        let journal_for_worker = Arc::clone(&journal);
        let queue = Arc::new((Mutex::new(OcrQueueState::new()), Condvar::new()));
        let queue_for_worker = Arc::clone(&queue);
        let dropped_samples = Arc::new(Mutex::new(HashMap::new()));
        let dropped_for_worker = Arc::clone(&dropped_samples);
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_for_worker = Arc::clone(&errors);
        let worker_alive = Arc::new(AtomicBool::new(true));
        let worker_alive_guard = Arc::clone(&worker_alive);
        let worker = thread::Builder::new()
            .name("proctoring-windows-ocr".into())
            .spawn(move || {
                let _lifecycle = WorkerLifecycle(worker_alive_guard);
                run_worker(
                    session_id,
                    journal_for_worker,
                    queue_for_worker,
                    dropped_for_worker,
                    errors_for_worker,
                )
            });
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(error) => {
                worker_alive.store(false, Ordering::Release);
                record_worker_error(&errors, format!("could not start OCR worker: {error}"));
                None
            }
        };
        Self {
            session_id,
            journal,
            queue,
            worker_alive,
            worker,
            last_sample_ns: HashMap::new(),
            dropped_samples,
            errors,
        }
    }

    /// Enqueue a display sample without waiting. `timestamp_ns` is already
    /// expressed on the recording's common monotonic timeline.
    pub(crate) fn submit(
        &mut self,
        source_id: &str,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        row_pitch: u32,
        pixel_format: &str,
        pixels: &[u8],
    ) {
        if !crate::analysis_budget::screen() {
            return;
        }
        if source_id.is_empty() || timestamp_ns == 0 {
            return;
        }
        if self
            .last_sample_ns
            .get(source_id)
            .is_some_and(|last| timestamp_ns.saturating_sub(*last) < SAMPLE_INTERVAL_NS)
        {
            return;
        }
        self.last_sample_ns
            .insert(source_id.to_owned(), timestamp_ns);
        let captured_at_ms = wall_clock_ms();

        if self.worker.is_none() || !self.worker_alive.load(Ordering::Acquire) {
            let output = unavailable_output(
                source_id,
                captured_at_ms,
                "native OCR worker could not be started",
            );
            if let Err(error) = append_result(&self.journal, self.session_id, timestamp_ns, output)
            {
                record_worker_error(&self.errors, error);
            }
            return;
        }

        let (queue_lock, _) = &*self.queue;
        let reserved = queue_lock
            .lock()
            .map(|mut queue| queue.reserve(source_id))
            .unwrap_or(false);
        if !reserved {
            record_dropped_sample(
                &self.dropped_samples,
                source_id,
                captured_at_ms,
                timestamp_ns,
            );
            return;
        }

        let job = match bounded_sample(width, height, row_pitch, pixel_format, pixels) {
            Ok((width, height, pixel_format, pixels)) => OcrJob::Frame(OcrFrame {
                source_id: source_id.to_owned(),
                timeline_offset_ns: timestamp_ns,
                captured_at_ms,
                width,
                height,
                pixel_format,
                pixels,
            }),
            Err(reason) => OcrJob::Invalid {
                source_id: source_id.to_owned(),
                timeline_offset_ns: timestamp_ns,
                captured_at_ms,
                reason,
            },
        };
        let (queue_lock, wake_worker) = &*self.queue;
        let enqueue_result = match queue_lock.lock() {
            Ok(mut queue) => queue.enqueue_reserved(job),
            Err(_) => {
                let output = unavailable_output(
                    source_id,
                    captured_at_ms,
                    "native OCR queue state is unavailable",
                );
                if let Err(error) =
                    append_result(&self.journal, self.session_id, timestamp_ns, output)
                {
                    record_worker_error(&self.errors, error);
                }
                return;
            }
        };
        match enqueue_result {
            Ok(()) => wake_worker.notify_one(),
            Err(job) => {
                let (source_id, captured_at_ms, timeline_offset_ns) = job_metadata(&job);
                record_dropped_sample(
                    &self.dropped_samples,
                    source_id,
                    captured_at_ms,
                    timeline_offset_ns,
                );
            }
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        let (queue_lock, wake_worker) = &*self.queue;
        if let Ok(mut queue) = queue_lock.lock() {
            queue.closed = true;
        }
        wake_worker.notify_all();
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

impl Drop for WindowsOcrSampler {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Produce a compact 4-byte-per-pixel sample, downsampling larger displays
/// before copying. The returned buffer is about 8 MiB maximum and always
/// within the 2.1-megapixel / 16-MiB per-sample queue bound.
fn bounded_sample(
    width: u32,
    height: u32,
    row_pitch: u32,
    pixel_format: &str,
    pixels: &[u8],
) -> Result<(u32, u32, &'static str, Vec<u8>), String> {
    if width == 0 || height == 0 {
        return Err("OCR frame dimensions must be non-zero".into());
    }
    let format = match pixel_format.to_ascii_lowercase().as_str() {
        "bgra" | "bgra8" | "bgra8unorm" | "b8g8r8a8unorm" => "BGRA",
        "rgba" | "rgba8" | "rgba8unorm" | "r8g8b8a8unorm" => "RGBA",
        _ => return Err(format!("unsupported OCR frame pixel format {pixel_format}")),
    };
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "OCR frame row size overflowed".to_owned())?;
    let source_stride = row_pitch as usize;
    if source_stride < row_bytes {
        return Err("OCR frame row pitch is shorter than its pixels".into());
    }
    let needed = source_stride
        .checked_mul(height as usize)
        .ok_or_else(|| "OCR frame size overflowed".to_owned())?;
    if needed > 32 * 1024 * 1024 {
        return Err("source OCR frame exceeds the 32-MiB capture bound".into());
    }
    if pixels.len() < needed {
        return Err("OCR frame pixel buffer is truncated".into());
    }

    let source_area = u64::from(width) * u64::from(height);
    let (target_width, target_height) = if source_area <= MAX_SAMPLED_PIXELS {
        (width, height)
    } else {
        let scale = (MAX_SAMPLED_PIXELS as f64 / source_area as f64).sqrt();
        let target_width = ((f64::from(width) * scale).floor() as u32).max(1);
        let target_height = ((f64::from(height) * scale).floor() as u32).max(1);
        let mut target_width = target_width;
        let mut target_height = target_height;
        while u64::from(target_width) * u64::from(target_height) > MAX_SAMPLED_PIXELS {
            if target_width >= target_height {
                target_width -= 1;
            } else {
                target_height -= 1;
            }
        }
        (target_width, target_height)
    };
    let output_len = (target_width as usize)
        .checked_mul(target_height as usize)
        .and_then(|area| area.checked_mul(4))
        .ok_or_else(|| "OCR sample size overflowed".to_owned())?;
    if output_len > MAX_SAMPLE_BYTES {
        return Err("OCR sample exceeds the 16-MiB copy bound".into());
    }
    let mut output = Vec::with_capacity(output_len);
    for y in 0..target_height {
        let source_y = ((u64::from(y) * u64::from(height)) / u64::from(target_height)) as usize;
        let row = source_y * source_stride;
        for x in 0..target_width {
            let source_x = ((u64::from(x) * u64::from(width)) / u64::from(target_width)) as usize;
            let offset = row + source_x * 4;
            output.extend_from_slice(&pixels[offset..offset + 4]);
        }
    }
    Ok((target_width, target_height, format, output))
}

fn run_worker(
    session_id: Uuid,
    journal: Arc<Mutex<Journal>>,
    queue: Arc<(Mutex<OcrQueueState>, Condvar)>,
    dropped_samples: Arc<Mutex<HashMap<String, DroppedSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
) {
    let mut backend_cache = None;
    loop {
        let job = {
            let (queue_lock, wake_worker) = &*queue;
            let mut state = match queue_lock.lock() {
                Ok(state) => state,
                Err(_) => {
                    record_worker_error(&errors, "OCR queue state lock was poisoned".into());
                    break;
                }
            };
            loop {
                if let Some(job) = state.pop_next() {
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = match wake_worker.wait(state) {
                    Ok(state) => state,
                    Err(_) => {
                        record_worker_error(&errors, "OCR queue wait was poisoned".into());
                        break None;
                    }
                };
            }
        };
        let Some(job) = job else {
            break;
        };
        for error in append_dropped_events(&journal, session_id, &dropped_samples) {
            record_worker_error(&errors, error);
        }
        if !crate::analysis_budget::screen() {
            backend_cache = None;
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
            OcrJob::Frame(frame) => {
                let output = match backend.availability() {
                    OcrAvailability::Unavailable(_) => backend.recognize(OcrRequest {
                        source_id: &frame.source_id,
                        captured_at_ms: frame.captured_at_ms,
                        image: &[],
                    }),
                    OcrAvailability::Available => match rgb_frame_to_ppm(
                        frame.width,
                        frame.height,
                        frame.width as usize * 4,
                        frame.pixel_format,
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
                };
                (output, frame.timeline_offset_ns)
            }
        };
        if let Err(error) = append_result(&journal, session_id, timeline_offset_ns, output) {
            record_worker_error(&errors, error);
        }
    }
    for error in append_dropped_events(&journal, session_id, &dropped_samples) {
        record_worker_error(&errors, error);
    }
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

fn unavailable_output(source_id: &str, captured_at_ms: i64, reason: &str) -> OcrOutput {
    let backend = proctoring_analysis_runtime::ocr::UnavailableOcrBackend::new(reason);
    backend.recognize(OcrRequest {
        source_id,
        captured_at_ms,
        image: &[],
    })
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
    // Windows `Recorder::timeline_ns` includes the same +1 ms origin used by
    // `timeline_ms`, so flooring here preserves the recorder's event offset.
    let occurred_at_ms = (timeline_offset_ns / 1_000_000).min(i64::MAX as u64) as i64;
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

fn append_dropped_events(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    dropped_samples: &Arc<Mutex<HashMap<String, DroppedSample>>>,
) -> Vec<String> {
    let mut pending = dropped_samples
        .lock()
        .map(|mut dropped| std::mem::take(&mut *dropped))
        .unwrap_or_default()
        .into_iter()
        .collect::<Vec<_>>();
    pending.sort_by_key(|(_, dropped)| dropped.timeline_offset_ns);
    let mut errors = Vec::new();
    for (source_id, dropped) in pending {
        let payload = serde_json::json!({
            "sourceId": source_id,
            "droppedSamples": dropped.count,
            "capturedAtMs": dropped.captured_at_ms,
            "timelineOffsetNs": dropped.timeline_offset_ns,
            "reason": "bounded OCR queue was full",
        });
        let result = serde_json::to_vec(&payload)
            .map_err(|error| error.to_string())
            .and_then(|payload| {
                journal
                    .lock()
                    .map_err(|_| "local journal lock unavailable".to_owned())?
                    .append_event_next(
                        session_id,
                        "analysis.ocr_overload",
                        (dropped.timeline_offset_ns / 1_000_000).min(i64::MAX as u64) as i64,
                        &payload,
                    )
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = result {
            errors.push(format!("could not append OCR overload event: {error}"));
        }
    }
    errors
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

fn record_worker_error(errors: &Arc<Mutex<Vec<String>>>, error: String) {
    if let Ok(mut errors) = errors.lock() {
        if errors.len() < 16 {
            errors.push(error);
        }
    }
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

    #[test]
    fn normalizes_windows_formats_and_downsamples_4k_within_bounds() {
        let width = 3840;
        let height = 2160;
        let pixels = vec![9u8; width as usize * height as usize * 4];
        let (sample_width, sample_height, format, sample) =
            bounded_sample(width, height, width * 4, "Bgra8", &pixels).unwrap();
        assert!(u64::from(sample_width) * u64::from(sample_height) <= MAX_SAMPLED_PIXELS);
        assert_eq!(format, "BGRA");
        assert_eq!(
            sample.len(),
            sample_width as usize * sample_height as usize * 4
        );
        assert!(sample.len() <= MAX_SAMPLE_BYTES);
    }

    #[test]
    fn bounded_sample_rejects_truncated_and_unknown_format() {
        assert!(bounded_sample(1, 1, 4, "Nv12", &[0; 4]).is_err());
        assert!(bounded_sample(2, 1, 8, "Rgba8", &[0; 4]).is_err());
    }

    #[test]
    fn windows_debug_format_preserves_channel_order_in_ppm_conversion() {
        let (width, height, format, sample) =
            bounded_sample(1, 1, 4, "Rgba8", &[1, 2, 3, 4]).unwrap();
        let ppm = rgb_frame_to_ppm(width, height, 4, format, &sample).unwrap();
        assert!(ppm.ends_with(&[1, 2, 3]));

        let (width, height, format, sample) =
            bounded_sample(1, 1, 4, "Bgra8", &[1, 2, 3, 4]).unwrap();
        let ppm = rgb_frame_to_ppm(width, height, 4, format, &sample).unwrap();
        assert!(ppm.ends_with(&[3, 2, 1]));
    }

    #[test]
    fn unavailable_runtime_result_has_explicit_provenance_and_reason() {
        let output = unavailable_output("display:1", 1234, "tesseract runtime missing");
        assert_eq!(output.status, OcrStatus::Unavailable);
        assert_eq!(output.reason.as_deref(), Some("tesseract runtime missing"));
        assert_eq!(
            output.provenance.component_id,
            "proctoring.native.ocr.tesseract"
        );
        assert!(output.provenance.component_version.is_none());
        assert!(output.provenance.model_sha256.is_none());
    }

    #[test]
    fn sample_cadence_is_tracked_per_source() {
        let mut last = HashMap::new();
        fn admit(last: &mut HashMap<String, u64>, source: &str, timestamp: u64) -> bool {
            if last
                .get(source)
                .is_some_and(|previous| timestamp.saturating_sub(*previous) < SAMPLE_INTERVAL_NS)
            {
                return false;
            }
            last.insert(source.into(), timestamp);
            true
        }
        assert!(admit(&mut last, "display:1", 1_000_000_000));
        assert!(!admit(&mut last, "display:1", 10_999_999_999));
        assert!(admit(&mut last, "display:1", 11_000_000_000));
        assert!(admit(&mut last, "display:2", 2_000_000_000));
    }

    #[test]
    fn overload_aggregation_retains_latest_offset_per_source() {
        let dropped = Arc::new(Mutex::new(HashMap::new()));
        record_dropped_sample(&dropped, "display:1", 1_000, 2_000_000);
        record_dropped_sample(&dropped, "display:1", 2_000, 3_000_000);
        let dropped = dropped.lock().unwrap();
        assert_eq!(dropped["display:1"].count, 2);
        assert_eq!(dropped["display:1"].timeline_offset_ns, 3_000_000);
        assert_eq!(dropped["display:1"].captured_at_ms, 2_000);
    }

    #[test]
    fn pending_queue_admits_a_four_display_burst_with_one_slot_per_source() {
        let mut queue = OcrQueueState::new();
        for source_index in 1..=MAX_DISPLAY_SOURCES {
            let source_id = format!("display:{source_index}");
            assert!(queue.reserve(&source_id));
            assert!(queue
                .enqueue_reserved(OcrJob::Invalid {
                    source_id,
                    timeline_offset_ns: source_index as u64 * 1_000_000,
                    captured_at_ms: 1_000 + source_index as i64,
                    reason: "test sample".into(),
                })
                .is_ok());
        }
        assert_eq!(queue.pending.len(), MAX_DISPLAY_SOURCES);

        assert!(
            !queue.reserve("display:5"),
            "pending slots are capped at four"
        );
        assert!(
            !queue.reserve("display:1"),
            "a source cannot occupy two pending slots"
        );

        for source_index in 1..=MAX_DISPLAY_SOURCES {
            let job = queue
                .pop_next()
                .expect("pending display sample is retained");
            assert_eq!(job_metadata(&job).0, format!("display:{source_index}"));
        }
        assert!(queue.pop_next().is_none());
    }
}
