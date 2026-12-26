//! Recording owns the sampler. No OS queries or journal writes on the media path.
use proctoring_analysis_runtime::budget::{Budget, Capacity, Sample};
use proctoring_client_core::Journal;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use uuid::Uuid;

// Only one recording can run in a desktop process. Expire permissions if the
// sampler stalls, even if the last measured state was healthy.
static PERMIT: AtomicU64 = AtomicU64::new(0);
fn tick() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}
fn allowed(level: Capacity) -> bool {
    let permit = PERMIT.load(Ordering::Acquire);
    permit & 3 >= level as u64 && tick() < permit >> 2
}
pub fn camera() -> bool {
    allowed(Capacity::Camera)
}
pub fn screen() -> bool {
    allowed(Capacity::Screen)
}
pub fn lightweight() -> bool {
    allowed(Capacity::Lightweight)
}

fn measure(system: &mut System, pid: Pid) -> Option<Sample> {
    system.refresh_cpu_usage();
    system.refresh_memory();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
    let root = system.process(pid)?;
    let mut resident_bytes = root.memory();
    let mut usage = root.cpu_usage();
    let mut family = HashSet::from([pid]);
    loop {
        let previous = family.len();
        for (id, proc) in system.processes() {
            if proc.thread_kind().is_none()
                && proc.parent().is_some_and(|parent| family.contains(&parent))
                && family.insert(*id)
            {
                resident_bytes = resident_bytes.saturating_add(proc.memory());
                usage += proc.cpu_usage();
            }
        }
        if previous == family.len() {
            break;
        }
    }
    Some(Sample {
        resident_bytes,
        client_cpu_percent: usage / system.cpus().len() as f32,
        available_bytes: system.available_memory(),
        system_cpu_percent: system.global_cpu_usage(),
    })
}

pub struct Monitor {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Monitor {
    pub fn start(session: Uuid, journal: Arc<Mutex<Journal>>, offset_ms: i64) -> Self {
        PERMIT.store(0, Ordering::Release);
        let (stop, stopped) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("analysis-budget".into())
            .spawn(move || monitor(session, journal, offset_ms, stopped))
            .ok();
        if worker.is_none() {
            tracing::warn!("resource sampler unavailable, disabling analysis");
        }
        Self { stop, worker }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        PERMIT.store(0, Ordering::Release);
    }
}

fn monitor(
    session: Uuid,
    journal: Arc<Mutex<Journal>>,
    offset_ms: i64,
    stopped: mpsc::Receiver<()>,
) {
    let mut system = System::new();
    let pid = Pid::from_u32(std::process::id());
    let origin = Instant::now();
    let mut budget = Budget::default();
    let mut previous = None;
    loop {
        let sample = measure(&mut system, pid);
        let level = budget.observe(origin.elapsed(), sample);
        PERMIT.store(((tick() + 1500) << 2) | level as u64, Ordering::Release);
        if previous != Some(level) {
            let state = match level {
                Capacity::Paused => "paused",
                Capacity::Lightweight => "lightweight",
                Capacity::Camera => "camera",
                Capacity::Screen => "screen",
            };
            let now = offset_ms
                .saturating_add(origin.elapsed().as_millis() as i64)
                .saturating_add(1);
            let data = serde_json::json!({"version":1,"permittedThrough":state,"elapsedMs":origin.elapsed().as_millis()});
            if let Ok(mut db) = journal.try_lock() {
                if db
                    .append_event_next(
                        session,
                        "analysis.capacity",
                        now,
                        data.to_string().as_bytes(),
                    )
                    .is_ok()
                {
                    previous = Some(level);
                }
            }
        }
        if !matches!(
            stopped.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}
