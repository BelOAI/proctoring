//! Recording owns the sampler. No OS queries or journal writes on the media path.
use proctoring_analysis_runtime::budget::{Budget, Capacity, Sample, PERMIT_MS};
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
// Live video uses its own hysteresis. It must not mistake the analysis
// restart grace period for continued CPU or memory pressure.
static LIVE_HEADROOM_UNTIL: AtomicU64 = AtomicU64::new(0);
pub fn live_pressure() -> bool {
    tick() >= LIVE_HEADROOM_UNTIL.load(Ordering::Acquire)
}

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
        LIVE_HEADROOM_UNTIL.store(0, Ordering::Release);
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

// Never lose the beginning of a capacity gap to journal contention. A drop
// takes effect before attempting a write. A restart waits until the gap was
// recorded, so even a busy journal cannot silently hide skipped analysis.
#[derive(Default)]
struct Transitions {
    recorded: Option<Capacity>,
    paused_at: Option<i64>,
}

impl Transitions {
    fn update(
        &mut self,
        requested: Capacity,
        elapsed_ms: i64,
        mut persist: impl FnMut(Capacity, i64) -> bool,
    ) -> Capacity {
        if self.recorded.is_none() || requested < self.recorded.unwrap_or(Capacity::Paused) {
            self.paused_at.get_or_insert(elapsed_ms);
        }
        if let Some(at) = self.paused_at {
            if !persist(Capacity::Paused, at) {
                return Capacity::Paused;
            }
            self.recorded = Some(Capacity::Paused);
            self.paused_at = None;
        }
        if self.recorded != Some(requested) && persist(requested, elapsed_ms) {
            self.recorded = Some(requested);
        }
        self.recorded.unwrap_or(Capacity::Paused).min(requested)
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
    let mut transitions = Transitions::default();
    loop {
        let sample = measure(&mut system, pid);
        let elapsed = origin.elapsed();
        let deadline = tick() + PERMIT_MS;
        LIVE_HEADROOM_UNTIL.store(
            if sample.as_ref().is_some_and(Sample::can_analyze) {
                deadline
            } else {
                0
            },
            Ordering::Release,
        );
        let requested = budget.observe(elapsed, sample);
        if requested == Capacity::Paused {
            PERMIT.store(0, Ordering::Release);
        }
        let level = transitions.update(requested, elapsed.as_millis() as i64, |level, ms| {
            let state = match level {
                Capacity::Paused => "paused",
                Capacity::Lightweight => "lightweight",
                Capacity::Camera => "camera",
                Capacity::Screen => "screen",
            };
            let now = offset_ms.saturating_add(ms).saturating_add(1);
            let data = serde_json::json!({"version":1,"permittedThrough":state,"elapsedMs":ms});
            journal.try_lock().is_ok_and(|mut db| {
                db.append_event_next(
                    session,
                    "analysis.capacity",
                    now,
                    data.to_string().as_bytes(),
                )
                .is_ok()
            })
        });
        PERMIT.store((deadline << 2) | level as u64, Ordering::Release);
        if !matches!(
            stopped.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_journal_does_not_lose_a_pause_or_allow_early_resume() {
        use Capacity::*;
        let mut state = Transitions::default();
        assert_eq!(state.update(Paused, 1, |_, _| true), Paused);
        assert_eq!(state.update(Screen, 15001, |_, _| true), Screen);
        assert_eq!(state.update(Paused, 15250, |_, _| false), Paused);
        assert_eq!(state.update(Lightweight, 21000, |_, _| false), Paused);
        let mut seen = Vec::new();
        assert_eq!(
            state.update(Camera, 26000, |level, at| {
                seen.push((level, at));
                level == Paused
            }),
            Paused
        );
        assert_eq!(seen, vec![(Paused, 15250), (Camera, 26000)]);
        assert_eq!(state.update(Camera, 26500, |_, _| true), Camera);
        assert_eq!(state.update(Screen, 31500, |_, _| false), Camera);
        assert_eq!(state.update(Screen, 32000, |_, _| true), Screen);
        assert_eq!(state.update(Paused, 32100, |_, _| true), Paused);
    }
}
