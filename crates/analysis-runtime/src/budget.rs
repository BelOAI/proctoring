//! Immediate admission control for optional work. Reporting windows are separate.
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Capacity {
    Paused,
    Lightweight,
    Camera,
    Screen,
}

pub struct Sample {
    pub resident_bytes: u64,
    pub client_cpu_percent: f32,
    pub available_bytes: u64,
    pub system_cpu_percent: f32,
}

impl Sample {
    fn can_analyze(&self) -> bool {
        self.resident_bytes > 0
            && self.resident_bytes < 512 * 1024 * 1024
            && (0.0..10.0).contains(&self.client_cpu_percent)
            && self.available_bytes >= 512 * 1024 * 1024
            && (0.0..90.0).contains(&self.system_cpu_percent)
    }
}

#[derive(Default)]
pub struct Budget {
    healthy_since: Option<Duration>,
    last_sample: Option<Duration>,
}

impl Budget {
    /// A missed watchdog interval requires fresh stable readings before restart.
    pub fn observe(&mut self, now: Duration, sample: Option<Sample>) -> Capacity {
        if self
            .last_sample
            .is_some_and(|last| now < last || now - last > Duration::from_secs(2))
        {
            self.healthy_since = None;
        }
        self.last_sample = Some(now);
        if !sample.is_some_and(|s| s.can_analyze()) {
            self.healthy_since = None;
            return Capacity::Paused;
        }
        match (now - *self.healthy_since.get_or_insert(now)).as_secs() {
            0..=4 => Capacity::Paused,
            5..=9 => Capacity::Lightweight,
            10..=14 => Capacity::Camera,
            _ => Capacity::Screen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn healthy() -> Sample {
        Sample {
            resident_bytes: 200 << 20,
            client_cpu_percent: 3.,
            available_bytes: 2048 << 20,
            system_cpu_percent: 35.,
        }
    }
    #[test]
    fn pressure_preempts_all_stages_and_requires_continuous_headroom() {
        for pressure in [
            Some(Sample {
                client_cpu_percent: 10.,
                ..healthy()
            }),
            Some(Sample {
                system_cpu_percent: 90.,
                ..healthy()
            }),
            Some(Sample {
                available_bytes: 256 << 20,
                ..healthy()
            }),
            Some(Sample {
                resident_bytes: 512 << 20,
                ..healthy()
            }),
            Some(Sample {
                client_cpu_percent: f32::NAN,
                ..healthy()
            }),
            None,
        ] {
            let mut budget = Budget::default();
            for second in 0..=16 {
                let expected = [
                    Capacity::Paused,
                    Capacity::Lightweight,
                    Capacity::Camera,
                    Capacity::Screen,
                ][second / 5];
                assert_eq!(
                    budget.observe(Duration::from_secs(second as u64), Some(healthy())),
                    expected
                );
            }
            assert_eq!(
                budget.observe(Duration::from_millis(16250), pressure),
                Capacity::Paused
            );
            for second in 17..=21 {
                assert_eq!(
                    budget.observe(Duration::from_secs(second), Some(healthy())),
                    Capacity::Paused
                );
            }
            assert_eq!(
                budget.observe(Duration::from_secs(23), None),
                Capacity::Paused
            );
            assert_eq!(
                budget.observe(Duration::from_secs(24), Some(healthy())),
                Capacity::Paused
            );
            assert_eq!(
                budget.observe(Duration::from_secs(40), Some(healthy())),
                Capacity::Paused
            );
        }
    }
}
