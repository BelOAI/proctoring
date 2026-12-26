//! Bounded analysis interfaces and technical detectors for native capture.
//!
//! Audio-level analysis is model-free and does not classify speech, speakers,
//! or misconduct. OCR is an optional external native backend; it ships no
//! runtime or traineddata and reports provenance and unavailable states.

pub mod activity;
pub mod budget;
pub mod face_presence;
pub mod gaze;
pub mod gaze_landmarks;
mod gaze_native;
pub mod ocr;
pub mod speech_overlap;
pub mod transcription;

use serde::Serialize;
use std::time::Duration;

const MAX_WINDOW_SAMPLES: usize = 96_000;
const MAX_SAMPLE_RATE: u32 = 192_000;
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_CHANNELS: u16 = 8;
const ACTIVE_RMS_THRESHOLD: f32 = 0.025;
const CLIPPED_SAMPLE_THRESHOLD: f32 = 0.999;
const CLIPPED_FRACTION_THRESHOLD: f32 = 0.01;
const MIN_STATE_CHANGE_INTERVAL_NS: u64 = Duration::from_millis(250).as_nanos() as u64;
const HEARTBEAT_NS: u64 = Duration::from_secs(10).as_nanos() as u64;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AudioLevelState {
    Activity,
    Quiet,
    Clipping,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioLevelObservation {
    pub source_id: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub state: AudioLevelState,
    pub rms: Option<f32>,
    pub peak: Option<f32>,
    pub clipped_fraction: Option<f32>,
    pub reason: Option<String>,
    pub provenance: AudioLevelProvenance,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioLevelProvenance {
    pub component_id: &'static str,
    pub component_version: &'static str,
    pub model_id: Option<&'static str>,
    pub configuration: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioLevelError {
    InvalidSource,
    InvalidFormat,
    InvalidTimestamp,
    OversizedWindow,
    NonFiniteSamples,
}

impl std::fmt::Display for AudioLevelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSource => "audio analysis source identifier is invalid",
            Self::InvalidFormat => "audio analysis sample rate, channels, or alignment is invalid",
            Self::InvalidTimestamp => "audio analysis timestamps are not monotonic",
            Self::OversizedWindow => "audio analysis window exceeds its bounded sample limit",
            Self::NonFiniteSamples => "audio analysis input contains a non-finite sample",
        })
    }
}

impl std::error::Error for AudioLevelError {}

/// Per-source state. Emits on level-state transitions and at most once every
/// ten seconds while a state remains unchanged. Call `mark_unavailable` when
/// the capture backend reports a dropped or discontinuous interval; the next
/// observed window begins a fresh state interval and never bridges the gap.
#[derive(Default)]
pub struct AudioLevelDetector {
    last_state: Option<AudioLevelState>,
    last_ended_at_ns: Option<u64>,
    last_emitted_at_ns: Option<u64>,
}

impl AudioLevelDetector {
    pub fn last_ended_at_ns(&self) -> Option<u64> {
        self.last_ended_at_ns
    }

    pub fn observe(
        &mut self,
        source_id: &str,
        started_at_ns: u64,
        sample_rate: u32,
        channels: u16,
        samples: &[f32],
    ) -> Result<Option<AudioLevelObservation>, AudioLevelError> {
        validate_source(source_id)?;
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate)
            || channels == 0
            || channels > MAX_CHANNELS
            || samples.is_empty()
            || samples.len() % usize::from(channels) != 0
        {
            return Err(AudioLevelError::InvalidFormat);
        }
        if samples.len() > MAX_WINDOW_SAMPLES {
            return Err(AudioLevelError::OversizedWindow);
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(AudioLevelError::NonFiniteSamples);
        }
        let frames = samples.len() / usize::from(channels);
        let duration_ns = (frames as u64)
            .saturating_mul(1_000_000_000)
            .checked_div(u64::from(sample_rate))
            .unwrap_or(0);
        let ended_at_ns = started_at_ns.saturating_add(duration_ns.max(1));
        if self
            .last_ended_at_ns
            .is_some_and(|previous| started_at_ns < previous)
        {
            return Err(AudioLevelError::InvalidTimestamp);
        }
        let energy = samples.iter().map(|sample| sample * sample).sum::<f32>();
        let rms = (energy / samples.len() as f32).sqrt();
        let peak = samples
            .iter()
            .map(|sample| sample.abs())
            .fold(0.0, f32::max);
        let clipped = samples
            .iter()
            .filter(|sample| sample.abs() >= CLIPPED_SAMPLE_THRESHOLD)
            .count() as f32
            / samples.len() as f32;
        let state = if clipped >= CLIPPED_FRACTION_THRESHOLD {
            AudioLevelState::Clipping
        } else if rms >= ACTIVE_RMS_THRESHOLD {
            AudioLevelState::Activity
        } else {
            AudioLevelState::Quiet
        };
        self.last_ended_at_ns = Some(
            self.last_ended_at_ns
                .map_or(ended_at_ns, |last| last.max(ended_at_ns)),
        );
        let elapsed_since_emit = self
            .last_emitted_at_ns
            .map(|last| ended_at_ns.saturating_sub(last));
        let state_changed = self.last_state.as_ref() != Some(&state);
        let should_emit = if self.last_state.is_none() {
            true
        } else {
            match elapsed_since_emit {
                None => true,
                Some(elapsed) if elapsed >= HEARTBEAT_NS => true,
                Some(elapsed) => state_changed && elapsed >= MIN_STATE_CHANGE_INTERVAL_NS,
            }
        };
        if !should_emit {
            return Ok(None);
        }
        self.last_state = Some(state.clone());
        self.last_emitted_at_ns = Some(
            self.last_emitted_at_ns
                .map_or(ended_at_ns, |last| last.max(ended_at_ns)),
        );
        Ok(Some(observation(
            source_id,
            started_at_ns,
            ended_at_ns,
            state,
            Some(rms),
            Some(peak),
            Some(clipped),
            None,
        )))
    }

    pub fn mark_unavailable(
        &mut self,
        source_id: &str,
        started_at_ns: u64,
        ended_at_ns: u64,
        reason: &str,
    ) -> Result<AudioLevelObservation, AudioLevelError> {
        validate_source(source_id)?;
        if started_at_ns == 0 || ended_at_ns <= started_at_ns || reason.trim().is_empty() {
            return Err(AudioLevelError::InvalidTimestamp);
        }
        self.last_state = None;
        self.last_ended_at_ns = Some(
            self.last_ended_at_ns
                .map_or(ended_at_ns, |last| last.max(ended_at_ns)),
        );
        self.last_emitted_at_ns = Some(
            self.last_emitted_at_ns
                .map_or(ended_at_ns, |last| last.max(ended_at_ns)),
        );
        Ok(observation(
            source_id,
            started_at_ns,
            ended_at_ns,
            AudioLevelState::Unavailable,
            None,
            None,
            None,
            Some(reason.to_owned()),
        ))
    }
}

fn validate_source(source_id: &str) -> Result<(), AudioLevelError> {
    if source_id.is_empty() || source_id.len() > 128 {
        return Err(AudioLevelError::InvalidSource);
    }
    Ok(())
}

fn observation(
    source_id: &str,
    started_at_ns: u64,
    ended_at_ns: u64,
    state: AudioLevelState,
    rms: Option<f32>,
    peak: Option<f32>,
    clipped_fraction: Option<f32>,
    reason: Option<String>,
) -> AudioLevelObservation {
    AudioLevelObservation {
        source_id: source_id.to_owned(),
        started_at_ns,
        ended_at_ns,
        state,
        rms,
        peak,
        clipped_fraction,
        reason,
        provenance: AudioLevelProvenance {
            component_id: "proctoring.native.audio-level",
            component_version: env!("CARGO_PKG_VERSION"),
            model_id: None,
            configuration: "rms>=0.025;clipped_fraction>=0.01;window<=96000",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_aggregate_audio_activity_and_emits_provenance() {
        let mut detector = AudioLevelDetector::default();
        let observed = detector
            .observe(
                "audio:microphone:1",
                1_000_000_000,
                48_000,
                1,
                &vec![0.1; 4_800],
            )
            .unwrap()
            .unwrap();
        assert_eq!(observed.state, AudioLevelState::Activity);
        assert_eq!(
            observed.provenance.component_id,
            "proctoring.native.audio-level"
        );
        assert!(observed.provenance.model_id.is_none());
    }

    #[test]
    fn quiet_heartbeat_is_bounded_and_gaps_reset_state() {
        let mut detector = AudioLevelDetector::default();
        let quiet = vec![0.0; 4_800];
        assert!(
            detector
                .observe("mic", 1_000_000_000, 48_000, 1, &quiet)
                .unwrap()
                .is_some()
        );
        assert!(
            detector
                .observe("mic", 1_100_000_000, 48_000, 1, &quiet)
                .unwrap()
                .is_none()
        );
        let gap = detector
            .mark_unavailable(
                "mic",
                1_200_000_000,
                2_000_000_000,
                "capture queue dropped data",
            )
            .unwrap();
        assert_eq!(gap.state, AudioLevelState::Unavailable);
        assert!(
            detector
                .observe("mic", 2_000_000_000, 48_000, 1, &quiet)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn rejects_unbounded_and_nonfinite_audio() {
        let mut detector = AudioLevelDetector::default();
        assert_eq!(
            detector
                .observe("mic", 1, 48_000, 1, &vec![0.0; MAX_WINDOW_SAMPLES + 1])
                .unwrap_err(),
            AudioLevelError::OversizedWindow
        );
        assert_eq!(
            detector
                .observe("mic", 1, 48_000, 1, &[f32::NAN])
                .unwrap_err(),
            AudioLevelError::NonFiniteSamples
        );
    }

    #[test]
    fn reports_clipping_and_rate_limits_transitions() {
        let mut detector = AudioLevelDetector::default();
        let mut clipped = vec![0.0; 1_000];
        clipped[..10].fill(1.0);
        assert_eq!(
            detector
                .observe("mic", 1_000_000_000, 48_000, 1, &clipped)
                .unwrap()
                .unwrap()
                .state,
            AudioLevelState::Clipping
        );

        let quiet = vec![0.0; 4_800];
        assert!(
            detector
                .observe("mic", 1_100_000_000, 48_000, 1, &quiet)
                .unwrap()
                .is_none()
        );
        let activity = detector
            .observe("mic", 1_300_000_000, 48_000, 1, &vec![0.1; 4_800])
            .unwrap()
            .unwrap();
        assert_eq!(activity.state, AudioLevelState::Activity);
    }

    #[test]
    fn rejects_overlapping_or_out_of_order_windows() {
        let mut detector = AudioLevelDetector::default();
        let quiet = vec![0.0; 4_800];
        detector
            .observe("mic", 1_000_000_000, 48_000, 1, &quiet)
            .unwrap();
        assert_eq!(
            detector
                .observe("mic", 1_050_000_000, 48_000, 1, &quiet)
                .unwrap_err(),
            AudioLevelError::InvalidTimestamp
        );
    }
}
