//! Bounded native OCR sampling for macOS display frames.
//!
//! The ScreenCaptureKit callback downsamples at the ten-second per-display
//! cadence before allocation. This module keeps one pending sample per source
//! so a busy display cannot starve the other displays.

use crate::macos_capture::MacLiveFrame;
use proctoring_analysis_runtime::ocr::{
    discover_or_unavailable, rgb_frame_to_ppm, NativeOcrBackend, OcrAvailability, OcrOutput,
    OcrRequest, OcrStatus, UnavailableOcrBackend,
};
use proctoring_client_core::Journal;
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_PENDING_SOURCES: usize = 4;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_PIXELS: u64 = 2_100_000;
const MAX_WORKER_ERRORS: usize = 16;

struct OcrFrame {
    source_id: String,
    timeline_offset_ns: u64,
    captured_at_ms: i64,
    width: u32,
    height: u32,
    row_stride: usize,
    pixels: Vec<u8>,
    invalid_reason: Option<String>,
}

#[derive(Clone, Copy)]
struct DroppedSample {
    count: u64,
    timeline_offset_ns: u64,
    captured_at_ms: i64,
}

#[derive(Default)]
struct Pending {
    jobs: HashMap<String, OcrFrame>,
    dropped: HashMap<String, DroppedSample>,
    closed: bool,
}

pub(crate) struct MacOcrSampler {
    session_id: Uuid,
    origin_nanoseconds: u64,
    journal: Arc<Mutex<Journal>>,
    last_sample_ns: HashMap<String, u64>,
    pending: Arc<(Mutex<Pending>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl MacOcrSampler {
    pub(crate) fn start(
        session_id: Uuid,
        origin_nanoseconds: u64,
        journal: Arc<Mutex<Journal>>,
    ) -> Self {
        let pending = Arc::new((Mutex::new(Pending::default()), Condvar::new()));
        let pending_worker = Arc::clone(&pending);
        let journal_for_worker = Arc::clone(&journal);
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_for_worker = Arc::clone(&errors);
        let worker = thread::Builder::new()
            .name("proctoring-macos-ocr".into())
            .spawn(move || {
                run_worker(
                    session_id,
                    journal_for_worker,
                    pending_worker,
                    errors_for_worker,
                )
            });
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(_) => {
                record_error(&errors, "native OCR worker could not be started");
                tracing::warn!(
                    "macOS OCR worker could not be started; samples will be unavailable"
                );
                None
            }
        };
        Self {
            session_id,
            origin_nanoseconds,
            journal,
            last_sample_ns: HashMap::new(),
            pending,
            worker,
            errors,
        }
    }

    /// Enqueue a compact BGRA display sample without waiting for analysis.
    /// Each source has at most one pending image, with a total bound of four.
    pub(crate) fn submit(&mut self, frame: MacLiveFrame) {
        if !crate::analysis_budget::screen() {
            return;
        }
        if frame.source_id.is_empty() || frame.timestamp_nanoseconds <= self.origin_nanoseconds {
            return;
        }
        if self
            .last_sample_ns
            .get(&frame.source_id)
            .is_some_and(|last| frame.timestamp_nanoseconds.saturating_sub(*last) < 10_000_000_000)
        {
            return;
        }
        self.last_sample_ns
            .insert(frame.source_id.clone(), frame.timestamp_nanoseconds);
        let offset = frame
            .timestamp_nanoseconds
            .saturating_sub(self.origin_nanoseconds)
            .max(1);
        let captured_at_ms = wall_clock_ms();
        if self.worker.is_none() {
            let backend = UnavailableOcrBackend::new("native OCR worker could not be started");
            let output = backend.recognize(OcrRequest {
                source_id: &frame.source_id,
                captured_at_ms,
                image: &[],
            });
            append_result(&self.journal, self.session_id, offset, output, &self.errors);
            return;
        }
        let mut pending = self
            .pending
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if frame.dropped_before > 0 {
            add_drop(
                &mut pending.dropped,
                &frame.source_id,
                frame.dropped_before,
                offset,
                captured_at_ms,
            );
        }
        let size = usize::try_from(frame.bytes_per_row)
            .ok()
            .and_then(|stride| stride.checked_mul(frame.height as usize));
        let pixels = u64::from(frame.width).saturating_mul(u64::from(frame.height));
        let invalid_reason = if frame.width == 0
            || frame.height == 0
            || pixels > MAX_PIXELS
            || frame.bytes_per_row < frame.width.saturating_mul(4)
            || size.is_none_or(|size| size > MAX_FRAME_BYTES || frame.pixels.len() < size)
        {
            Some("macOS OCR sample violates its bounded BGRA frame contract".to_owned())
        } else {
            None
        };
        if !pending.jobs.contains_key(&frame.source_id) && pending.jobs.len() >= MAX_PENDING_SOURCES
        {
            add_drop(
                &mut pending.dropped,
                &frame.source_id,
                1,
                offset,
                captured_at_ms,
            );
            drop(pending);
            self.pending.1.notify_one();
            return;
        }
        if pending.jobs.contains_key(&frame.source_id) {
            add_drop(
                &mut pending.dropped,
                &frame.source_id,
                1,
                offset,
                captured_at_ms,
            );
        }
        let row_stride = frame.bytes_per_row as usize;
        let source_id = frame.source_id;
        let width = frame.width;
        let height = frame.height;
        let pixels = if invalid_reason.is_none() {
            frame.pixels
        } else {
            Vec::new()
        };
        pending.jobs.insert(
            source_id.clone(),
            OcrFrame {
                source_id,
                timeline_offset_ns: offset,
                captured_at_ms,
                width,
                height,
                row_stride,
                pixels,
                invalid_reason,
            },
        );
        drop(pending);
        self.pending.1.notify_one();
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        let mut pending = self
            .pending
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.closed = true;
        self.pending.1.notify_all();
        drop(pending);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                record_error(&self.errors, "macOS OCR worker panicked");
            }
        }
        self.errors
            .lock()
            .map(|mut errors| std::mem::take(&mut *errors))
            .unwrap_or_else(|_| vec!["macOS OCR error state is unavailable".into()])
    }
}

impl Drop for MacOcrSampler {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn run_worker(
    session_id: Uuid,
    journal: Arc<Mutex<Journal>>,
    pending: Arc<(Mutex<Pending>, Condvar)>,
    errors: Arc<Mutex<Vec<String>>>,
) {
    let mut backend_cache = None;
    loop {
        let (job, dropped, closed) = {
            let mut state = pending.0.lock().unwrap_or_else(|error| error.into_inner());
            while state.jobs.is_empty() && state.dropped.is_empty() && !state.closed {
                state = pending
                    .1
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            let job = take_next_job(&mut state);
            let dropped = std::mem::take(&mut state.dropped);
            (job, dropped, state.closed)
        };
        append_dropped_events(&journal, session_id, dropped, &errors);
        let Some(frame) = job else {
            if closed {
                break;
            }
            continue;
        };
        if !crate::analysis_budget::screen() {
            backend_cache = None;
            continue;
        }
        let backend =
            &**backend_cache.get_or_insert_with(|| discover_or_unavailable(&["eng", "rus", "bel"]));
        let output = if let Some(reason) = frame.invalid_reason {
            failed_output(backend, &frame.source_id, frame.captured_at_ms, reason)
        } else {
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
                    "BGRA",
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
            }
        };
        append_result(
            &journal,
            session_id,
            frame.timeline_offset_ns,
            output,
            &errors,
        );
    }
}

fn take_next_job(pending: &mut Pending) -> Option<OcrFrame> {
    let source_id = pending
        .jobs
        .iter()
        .min_by_key(|(_, frame)| frame.timeline_offset_ns)
        .map(|(source_id, _)| source_id.clone())?;
    pending.jobs.remove(&source_id)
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
    result: OcrOutput,
    errors: &Arc<Mutex<Vec<String>>>,
) {
    let payload = serde_json::json!({
        "timelineOffsetNs": timeline_offset_ns,
        "result": result,
    });
    let Ok(payload) = serde_json::to_vec(&payload) else {
        record_error(errors, "OCR result could not be serialized");
        return;
    };
    let occurred_at_ms = (timeline_offset_ns / 1_000_000).min(i64::MAX as u64).max(1) as i64;
    let Ok(mut journal) = journal.lock() else {
        record_error(errors, "OCR result could not lock the local journal");
        return;
    };
    if journal
        .append_event_next(session_id, "analysis.ocr", occurred_at_ms, &payload)
        .is_err()
    {
        record_error(
            errors,
            "OCR result could not be appended to the local journal",
        );
    }
}

fn append_dropped_events(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    dropped: HashMap<String, DroppedSample>,
    errors: &Arc<Mutex<Vec<String>>>,
) {
    let mut dropped = dropped.into_iter().collect::<Vec<_>>();
    dropped.sort_by_key(|(_, item)| item.timeline_offset_ns);
    for (source_id, item) in dropped {
        let payload = serde_json::json!({
            "sourceId": source_id,
            "droppedSamples": item.count,
            "capturedAtMs": item.captured_at_ms,
            "timelineOffsetNs": item.timeline_offset_ns,
            "reason": "bounded per-display OCR slot replaced or skipped a sample",
        });
        let Ok(payload) = serde_json::to_vec(&payload) else {
            record_error(errors, "OCR overload event could not be serialized");
            continue;
        };
        let occurred_at_ms = (item.timeline_offset_ns / 1_000_000)
            .min(i64::MAX as u64)
            .max(1) as i64;
        let Ok(mut journal) = journal.lock() else {
            record_error(
                errors,
                "OCR overload event could not lock the local journal",
            );
            continue;
        };
        if journal
            .append_event_next(
                session_id,
                "analysis.ocr_overload",
                occurred_at_ms,
                &payload,
            )
            .is_err()
        {
            record_error(
                errors,
                "OCR overload event could not be appended to the local journal",
            );
        }
    }
}

fn record_error(errors: &Arc<Mutex<Vec<String>>>, error: &str) {
    if let Ok(mut errors) = errors.lock() {
        if errors.len() < MAX_WORKER_ERRORS {
            errors.push(error.to_owned());
        }
    }
}

fn add_drop(
    dropped: &mut HashMap<String, DroppedSample>,
    source_id: &str,
    count: u64,
    timeline_offset_ns: u64,
    captured_at_ms: i64,
) {
    let entry = dropped
        .entry(source_id.to_owned())
        .or_insert(DroppedSample {
            count: 0,
            timeline_offset_ns,
            captured_at_ms,
        });
    entry.count = entry.count.saturating_add(count);
    entry.timeline_offset_ns = timeline_offset_ns;
    entry.captured_at_ms = captured_at_ms;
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
    fn overloads_are_aggregated_per_source_and_keep_latest_offset() {
        let mut dropped = HashMap::new();
        add_drop(&mut dropped, "display:1", 2, 10_000_000, 1_000);
        add_drop(&mut dropped, "display:1", 1, 20_000_000, 2_000);
        assert_eq!(dropped["display:1"].count, 3);
        assert_eq!(dropped["display:1"].timeline_offset_ns, 20_000_000);
        assert_eq!(dropped["display:1"].captured_at_ms, 2_000);
    }

    #[test]
    fn worker_errors_are_bounded_and_do_not_include_sensitive_context() {
        let errors = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..(MAX_WORKER_ERRORS + 3) {
            record_error(
                &errors,
                "OCR result could not be appended to the local journal",
            );
        }
        let errors = errors.lock().unwrap();
        assert_eq!(errors.len(), MAX_WORKER_ERRORS);
        assert!(errors
            .iter()
            .all(|error| error == "OCR result could not be appended to the local journal"));
    }

    #[test]
    fn four_displays_can_each_hold_an_independent_pending_slot() {
        let mut pending = Pending::default();
        for index in 1..=4 {
            pending.jobs.insert(
                format!("display:{index}"),
                OcrFrame {
                    source_id: format!("display:{index}"),
                    timeline_offset_ns: index * 1_000_000,
                    captured_at_ms: 1,
                    width: 1,
                    height: 1,
                    row_stride: 4,
                    pixels: vec![0; 4],
                    invalid_reason: None,
                },
            );
        }
        assert_eq!(pending.jobs.len(), 4);
        let next = take_next_job(&mut pending).unwrap();
        assert_eq!(next.source_id, "display:1");
        assert_eq!(pending.jobs.len(), 3);
    }
}
