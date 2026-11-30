//! X11 input activity sampling with category counts only.
//!
//! The RECORD extension runs on a dedicated thread. Event packets are parsed
//! transiently and reduced immediately to four counters. Wayland and X servers
//! without RECORD explicitly report unavailable; no keycode, coordinate,
//! window, or client data is retained.

use proctoring_analysis_runtime::activity::{
    InputActivityAccumulator, InputActivityError, InputActivityObservation, InputActivityState,
    InputSignalKind,
};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use thiserror::Error;
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        record::{self, ConnectionExt as _},
        xproto,
    },
    rust_connection::RustConnection,
};

const INPUT_WINDOW_NS: u64 = 5_000_000_000;
const START_DEADLINE: Duration = Duration::from_secs(3);
const RECORD_FROM_SERVER: u8 = 0;
const START_OF_DATA: u8 = 4;
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const X11_EVENT_BYTES: usize = 32;
const MAX_PROCESS_ENTRIES: usize = 4096;
const MAX_COMM_BYTES: usize = 16;
const LINUX_COMM_TRUNCATION_BYTES: usize = 15;

/// Bounded Linux process-name snapshot. PIDs are used only transiently to read
/// `/proc/<pid>/comm`; they are never returned or retained. Linux `comm` names
/// are limited to 15 bytes and may be changed by the process, so snapshots
/// containing a full-length name are marked incomplete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxProcessSnapshot {
    pub names: Vec<String>,
    pub inaccessible_count: u32,
    pub possibly_truncated_names: bool,
}

#[derive(Debug, Error)]
pub enum LinuxProcessSnapshotError {
    #[error("Linux process table is unavailable: {0}")]
    ProcUnavailable(String),
}

/// Enumerate bounded process names from Linux `/proc` without reading process
/// IDs into the result, executable paths, arguments, or window metadata.
pub fn snapshot_linux_processes() -> Result<LinuxProcessSnapshot, LinuxProcessSnapshotError> {
    snapshot_linux_processes_from(Path::new("/proc"))
}

fn snapshot_linux_processes_from(
    root: &Path,
) -> Result<LinuxProcessSnapshot, LinuxProcessSnapshotError> {
    let entries = fs::read_dir(root)
        .map_err(|error| LinuxProcessSnapshotError::ProcUnavailable(error.to_string()))?;
    let mut names = BTreeSet::new();
    let mut examined = 0usize;
    let mut inaccessible_count = 0u32;
    let mut possibly_truncated_names = false;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                inaccessible_count = inaccessible_count.saturating_add(1);
                continue;
            }
        };
        let process_id = entry.file_name();
        let process_id = process_id.to_string_lossy();
        if process_id.is_empty() || !process_id.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if examined == MAX_PROCESS_ENTRIES {
            inaccessible_count = inaccessible_count.saturating_add(1);
            break;
        }
        examined += 1;

        // Numeric directory names prevent traversal outside procfs. The
        // process identifier remains local to this iteration only.
        let comm_path = entry.path().join("comm");
        let mut bytes = Vec::with_capacity(MAX_COMM_BYTES + 1);
        let read_result = fs::File::open(comm_path).and_then(|file| {
            file.take((MAX_COMM_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
        });
        if read_result.is_err() || bytes.is_empty() || bytes.len() > MAX_COMM_BYTES {
            inaccessible_count = inaccessible_count.saturating_add(1);
            continue;
        }
        let name = String::from_utf8_lossy(&bytes);
        let name = name.trim_end_matches(&['\r', '\n'][..]);
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.chars().any(char::is_control)
        {
            inaccessible_count = inaccessible_count.saturating_add(1);
            continue;
        }
        if name.len() >= LINUX_COMM_TRUNCATION_BYTES {
            possibly_truncated_names = true;
        }
        names.insert(name.to_owned());
    }
    Ok(LinuxProcessSnapshot {
        names: names.into_iter().collect(),
        inaccessible_count,
        possibly_truncated_names,
    })
}

#[derive(Debug, Error)]
pub enum LinuxInputActivityError {
    #[error(
        "global input activity is unavailable on Wayland; compositor input portals are not exposed"
    )]
    WaylandUnavailable,
    #[error("X11 input activity is unsupported: {0}")]
    Unsupported(String),
    #[error("X11 RECORD input activity failed: {0}")]
    Backend(String),
    #[error("X11 input activity worker did not initialize before the deadline")]
    StartTimeout,
    #[error("X11 input activity worker stopped unexpectedly")]
    WorkerStopped,
    #[error(transparent)]
    Activity(#[from] InputActivityError),
}

#[derive(Default)]
struct InputCounters {
    keys: AtomicU32,
    movement: AtomicU32,
    clicks: AtomicU32,
    scroll: AtomicU32,
}

impl InputCounters {
    fn increment(&self, kind: InputSignalKind) {
        let counter = match kind {
            InputSignalKind::KeyPress => &self.keys,
            InputSignalKind::PointerMove => &self.movement,
            InputSignalKind::PointerClick => &self.clicks,
            InputSignalKind::Scroll => &self.scroll,
        };
        let mut value = counter.load(Ordering::Relaxed);
        while value != u32::MAX {
            match counter.compare_exchange_weak(
                value,
                value.saturating_add(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => value = observed,
            }
        }
    }

    fn take(&self) -> [(InputSignalKind, u32); 4] {
        [
            (
                InputSignalKind::KeyPress,
                self.keys.swap(0, Ordering::AcqRel),
            ),
            (
                InputSignalKind::PointerMove,
                self.movement.swap(0, Ordering::AcqRel),
            ),
            (
                InputSignalKind::PointerClick,
                self.clicks.swap(0, Ordering::AcqRel),
            ),
            (
                InputSignalKind::Scroll,
                self.scroll.swap(0, Ordering::AcqRel),
            ),
        ]
    }
}

/// X11 global input sampler. It stores no raw event packets or input values.
pub struct X11InputSampler {
    accumulator: InputActivityAccumulator,
    counters: Arc<InputCounters>,
    running: Arc<AtomicBool>,
    cancel_start: Arc<AtomicBool>,
    stop: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
    window_start_ns: u64,
}

impl X11InputSampler {
    /// Start only in an X11 session. On Wayland, report explicit unavailability
    /// rather than observing a partial XWayland-only subset of input.
    pub fn start(window_start_ns: u64) -> Result<Self, LinuxInputActivityError> {
        match std::env::var("XDG_SESSION_TYPE") {
            Ok(kind) if kind.eq_ignore_ascii_case("wayland") => {
                return Err(LinuxInputActivityError::WaylandUnavailable);
            }
            Ok(kind) if kind.eq_ignore_ascii_case("x11") => {}
            _ => {
                return Err(LinuxInputActivityError::Unsupported(
                    "XDG_SESSION_TYPE is not explicitly x11".into(),
                ));
            }
        }

        let counters = Arc::new(InputCounters::default());
        let running = Arc::new(AtomicBool::new(false));
        let cancel_start = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = mpsc::sync_channel(1);
        let (ready, initialized) = mpsc::sync_channel(1);
        let worker_counters = Arc::clone(&counters);
        let worker_running = Arc::clone(&running);
        let worker_cancel = Arc::clone(&cancel_start);
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("proctoring-linux-x11-input-record".into())
            .spawn(move || {
                let result = run_record_worker(
                    worker_counters,
                    Arc::clone(&worker_running),
                    worker_cancel,
                    stopped,
                    worker_stop,
                    ready,
                );
                if let Err(error) = result {
                    let _ = error;
                }
                worker_running.store(false, Ordering::Release);
            })
            .map_err(|error| LinuxInputActivityError::Backend(error.to_string()))?;

        match initialized.recv_timeout(START_DEADLINE) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = worker.join();
                return Err(LinuxInputActivityError::Backend(error));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel_start.store(true, Ordering::Release);
                drop(worker); // Startup is cancelled at the next setup boundary.
                return Err(LinuxInputActivityError::StartTimeout);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                return Err(LinuxInputActivityError::WorkerStopped);
            }
        }

        let accumulator =
            InputActivityAccumulator::new("input:linux", window_start_ns, INPUT_WINDOW_NS)?;
        Ok(Self {
            accumulator,
            counters,
            running,
            cancel_start,
            stop: Some(stop),
            worker: Some(worker),
            window_start_ns,
        })
    }

    /// Close fixed count windows using a caller-supplied session monotonic time.
    pub fn poll(
        &mut self,
        now_ns: u64,
    ) -> Result<Vec<InputActivityObservation>, LinuxInputActivityError> {
        if !self.running.load(Ordering::Acquire) {
            return Err(LinuxInputActivityError::WorkerStopped);
        }
        let observations = self.accumulator.advance(now_ns)?;
        if let Some(last) = observations.last() {
            self.window_start_ns = last.ended_at_ns;
        }
        if observations
            .iter()
            .any(|observation| observation.state == InputActivityState::Unavailable)
        {
            // The native counters have no per-event timestamps. Discard counts
            // spanning a missed timer gap instead of assigning them to the
            // later window as if their timing were known.
            let _ = self.counters.take();
            return Ok(observations);
        }
        let mut event_budget = 100_001usize;
        for (kind, count) in self.counters.take() {
            let retained = (count as usize).min(event_budget);
            for _ in 0..retained {
                self.accumulator.record_signal(kind, now_ns)?;
            }
            event_budget = event_budget.saturating_sub(retained);
            if retained < count as usize {
                // One over-limit signal is enough to mark this fixed window
                // partial; the raw excess is discarded.
                self.accumulator.record_signal(kind, now_ns)?;
            }
        }
        Ok(observations)
    }

    /// Stop the X11 stream and close the tail as unavailable because it is
    /// shorter than a complete sampled window.
    pub fn stop(
        mut self,
        ended_at_ns: u64,
        reason: &str,
    ) -> Result<Option<InputActivityObservation>, LinuxInputActivityError> {
        self.shutdown();
        if ended_at_ns <= self.window_start_ns {
            return Ok(None);
        }
        Ok(Some(
            self.accumulator.mark_unavailable(ended_at_ns, reason)?,
        ))
    }

    fn shutdown(&mut self) {
        self.cancel_start.store(true, Ordering::Release);
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for X11InputSampler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_record_worker(
    counters: Arc<InputCounters>,
    running: Arc<AtomicBool>,
    cancel_start: Arc<AtomicBool>,
    stopped: Receiver<()>,
    stop_signal: SyncSender<()>,
    ready: SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let (control, _) = x11rb::connect(None).map_err(|error| error.to_string())?;
    let (data, _) = x11rb::connect(None).map_err(|error| error.to_string())?;
    if control
        .extension_information(record::X11_EXTENSION_NAME)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Err("X11 server does not expose the RECORD extension".into());
    }
    control
        .record_query_version(
            record::X11_XML_VERSION.0 as u16,
            record::X11_XML_VERSION.1 as u16,
        )
        .map_err(|error| error.to_string())?
        .reply()
        .map_err(|error| error.to_string())?;

    let context = control.generate_id().map_err(|error| error.to_string())?;
    let empty = record::Range8 { first: 0, last: 0 };
    let empty_ext = record::ExtRange {
        major: empty,
        minor: record::Range16 { first: 0, last: 0 },
    };
    let range = record::Range {
        core_requests: empty,
        core_replies: empty,
        ext_requests: empty_ext,
        ext_replies: empty_ext,
        delivered_events: empty,
        device_events: record::Range8 {
            first: xproto::KEY_PRESS_EVENT,
            last: xproto::MOTION_NOTIFY_EVENT,
        },
        errors: empty,
        client_started: false,
        client_died: false,
    };
    control
        .record_create_context(context, 0, &[record::CS::ALL_CLIENTS.into()], &[range])
        .map_err(|error| error.to_string())?
        .check()
        .map_err(|error| error.to_string())?;

    if cancel_start.load(Ordering::Acquire) {
        if let Ok(cookie) = control.record_free_context(context) {
            let _ = cookie.check();
        }
        return Err("X11 input sampler startup was cancelled".into());
    }

    let controller = thread::Builder::new()
        .name("proctoring-linux-x11-record-control".into())
        .spawn(move || {
            let _ = stopped.recv();
            if let Ok(cookie) = control.record_disable_context(context) {
                let _ = cookie.check();
            }
            if let Ok(cookie) = control.record_free_context(context) {
                let _ = cookie.check();
            }
        })
        .map_err(|error| error.to_string())?;

    running.store(true, Ordering::Release);
    let _ = ready.send(Ok(()));
    let result = if cancel_start.load(Ordering::Acquire) {
        Ok(())
    } else {
        read_recorded_events(&data, context, &counters)
    };
    let _ = stop_signal.try_send(());
    let _ = controller.join();
    result
}

fn read_recorded_events(
    data: &RustConnection,
    context: u32,
    counters: &InputCounters,
) -> Result<(), String> {
    let replies = data
        .record_enable_context(context)
        .map_err(|error| error.to_string())?;
    for reply in replies {
        let reply = reply.map_err(|error| error.to_string())?;
        if reply.client_swapped {
            return Err("X11 RECORD byte-swapped event streams are unsupported".into());
        }
        match reply.category {
            RECORD_FROM_SERVER => process_event_bytes(&reply.data, counters)?,
            START_OF_DATA => {}
            _ => {}
        }
    }
    Ok(())
}

fn process_event_bytes(data: &[u8], counters: &InputCounters) -> Result<(), String> {
    if data.len() > MAX_REPLY_BYTES || data.len() % X11_EVENT_BYTES != 0 {
        return Err("X11 RECORD event chunk exceeded bounds or was malformed".into());
    }
    for event in data.chunks_exact(X11_EVENT_BYTES) {
        // SendEvent packets are synthetic. Discard them; event payload bytes
        // beyond the response type and button number are never inspected.
        if event[0] & 0x80 != 0 {
            continue;
        }
        match event[0] & 0x7f {
            xproto::KEY_PRESS_EVENT => counters.increment(InputSignalKind::KeyPress),
            xproto::BUTTON_PRESS_EVENT => {
                let kind = if (4..=7).contains(&event[1]) {
                    InputSignalKind::Scroll
                } else {
                    InputSignalKind::PointerClick
                };
                counters.increment(kind);
            }
            xproto::MOTION_NOTIFY_EVENT => counters.increment(InputSignalKind::PointerMove),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn proc_fixture() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("proctoring-proc-fixture-{nonce}"))
    }

    fn write_comm(root: &Path, process_id: &str, comm: &[u8]) {
        let process = root.join(process_id);
        fs::create_dir_all(&process).unwrap();
        fs::write(process.join("comm"), comm).unwrap();
    }

    fn event(response_type: u8, detail: u8) -> [u8; X11_EVENT_BYTES] {
        let mut bytes = [0; X11_EVENT_BYTES];
        bytes[0] = response_type;
        bytes[1] = detail;
        bytes
    }

    #[test]
    fn records_only_counts_and_classifies_wheel_buttons_as_scroll() {
        let counters = InputCounters::default();
        let mut data = Vec::new();
        data.extend_from_slice(&event(xproto::KEY_PRESS_EVENT, 38));
        data.extend_from_slice(&event(xproto::BUTTON_PRESS_EVENT, 1));
        data.extend_from_slice(&event(xproto::BUTTON_PRESS_EVENT, 4));
        data.extend_from_slice(&event(xproto::MOTION_NOTIFY_EVENT, 0));
        process_event_bytes(&data, &counters).unwrap();
        assert_eq!(
            counters.take(),
            [
                (InputSignalKind::KeyPress, 1),
                (InputSignalKind::PointerMove, 1),
                (InputSignalKind::PointerClick, 1),
                (InputSignalKind::Scroll, 1),
            ]
        );
    }

    #[test]
    fn ignores_synthetic_events_and_rejects_unbounded_chunks() {
        let counters = InputCounters::default();
        let synthetic = event(xproto::KEY_PRESS_EVENT | 0x80, 39);
        process_event_bytes(&synthetic, &counters).unwrap();
        assert_eq!(counters.take()[0].1, 0);
        assert!(
            process_event_bytes(&vec![0; MAX_REPLY_BYTES + X11_EVENT_BYTES], &counters).is_err()
        );
        assert!(process_event_bytes(&[0; 31], &counters).is_err());
    }

    #[test]
    fn proc_snapshot_keeps_only_unique_names_and_marks_incomplete_reads() {
        let root = proc_fixture();
        fs::create_dir_all(&root).unwrap();
        write_comm(&root, "101", b"exam-client\n");
        write_comm(&root, "202", b"exam-client\n");
        write_comm(&root, "303", b"abcdefghijklmno\n");
        write_comm(&root, "404", b"../private\n");
        fs::create_dir_all(root.join("self")).unwrap();
        fs::create_dir_all(root.join("505")).unwrap(); // Missing comm is partial.
        fs::write(root.join("sysctl"), b"ignored").unwrap();

        let snapshot = snapshot_linux_processes_from(&root).unwrap();
        assert_eq!(snapshot.names, ["abcdefghijklmno", "exam-client"]);
        assert!(snapshot.possibly_truncated_names);
        assert_eq!(snapshot.inaccessible_count, 2);
        assert!(!snapshot.names.iter().any(|name| name.contains("101")));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn proc_snapshot_reports_unavailable_when_proc_root_cannot_be_read() {
        let missing = proc_fixture();
        assert!(matches!(
            snapshot_linux_processes_from(&missing),
            Err(LinuxProcessSnapshotError::ProcUnavailable(_))
        ));
    }
}
