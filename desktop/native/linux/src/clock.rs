use std::time::Instant;

/// One monotonic process clock shared by capture sources.
///
/// Construct it once when the admitted recording starts and pass the same
/// instance to display, camera and audio workers. Values are elapsed
/// nanoseconds; wall-clock time is deliberately not used for synchronization.
#[derive(Clone, Debug)]
pub struct SessionClock {
    started: Instant,
    offset_ns: u64,
}

impl SessionClock {
    pub fn start() -> Self {
        Self::start_at(0)
    }

    /// Start a new process-local monotonic clock at a previously journaled
    /// session offset. This resumes a session timeline without using wall
    /// time as the media clock.
    pub fn start_at(offset_ns: u64) -> Self {
        Self {
            started: Instant::now(),
            offset_ns,
        }
    }

    pub fn now_ns(&self) -> u64 {
        self.offset_ns
            .saturating_add(self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64)
    }
}
