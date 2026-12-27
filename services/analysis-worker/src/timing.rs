//! Optional aggregate phase measurements for one synchronous queue job.
//! No object identifiers, URLs, credentials or model output are collected.
use serde::Serialize;
use std::{cell::RefCell, collections::BTreeMap, time::Instant};

#[derive(Default, Serialize)]
struct Phase {
    calls: u64,
    elapsed_us: u128,
}

thread_local! {
    static PHASES: RefCell<Option<BTreeMap<&'static str, Phase>>> = const { RefCell::new(None) };
}

pub(crate) struct Report(Instant);

impl Report {
    pub(crate) fn start() -> Option<Self> {
        if std::env::var("PROCTORING_ANALYSIS_TIMINGS").as_deref() != Ok("1") {
            return None;
        }
        PHASES.set(Some(BTreeMap::new()));
        Some(Self(Instant::now()))
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        let phases = PHASES.take();
        eprintln!(
            "{}",
            serde_json::json!({
                "analysis_phases": phases, "total_us": self.0.elapsed().as_micros()
            })
        );
    }
}

pub(crate) fn measure<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    if !PHASES.with_borrow(Option::is_some) {
        return f();
    }
    let start = Instant::now();
    let result = f();
    PHASES.with_borrow_mut(|phases| {
        if let Some(phases) = phases {
            let phase = phases.entry(name).or_default();
            phase.calls += 1;
            phase.elapsed_us += start.elapsed().as_micros();
        }
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_attempts_are_counted_without_recording_values() {
        PHASES.set(Some(BTreeMap::new()));
        let failure: Result<(), _> = measure("read", || Err("private"));
        assert_eq!(failure, Err("private"));
        assert_eq!(measure("read", || 5), 5);
        let phases = PHASES.take().unwrap();
        assert_eq!(phases["read"].calls, 2);
        assert!(!serde_json::to_string(&phases).unwrap().contains("private"));
        assert_eq!(measure("read", || 6), 6);
        assert!(PHASES.take().is_none());
    }
}
