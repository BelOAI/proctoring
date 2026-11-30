//! Privacy-preserving input activity aggregation and host-policy process risk.
//!
//! This module contains no platform hooks and no olympiad rules. Native
//! capture adapters may submit aggregate input signals and executable
//! basenames; the host supplies versioned process rules. Key contents,
//! pointer coordinates, window titles, command lines, and unflagged process
//! names are never accepted or emitted.

use serde::Serialize;
use std::collections::HashMap;

const COMPONENT_ID: &str = "proctoring.native.activity";
const PROCESS_SOURCE_ID: &str = "process:local";
const MAX_SOURCE_ID_BYTES: usize = 128;
const MAX_REASON_BYTES: usize = 512;
const MAX_WINDOW_NS: u64 = 60_000_000_000;
const MAX_EVENTS_PER_WINDOW: u32 = 100_000;
const MAX_PROCESS_ENTRIES: usize = 4_096;
const MAX_PROCESS_NAME_BYTES: usize = 128;
const MAX_POLICY_VERSION_BYTES: usize = 64;
const MAX_PROCESS_RULES: usize = 128;
const MAX_RULE_MATCHES: usize = 64;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputSignalKind {
    KeyPress,
    PointerMove,
    PointerClick,
    Scroll,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InputSignalCounts {
    pub key_presses: u32,
    pub pointer_moves: u32,
    pub pointer_clicks: u32,
    pub scroll_events: u32,
    pub dropped_events: u32,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputActivityState {
    Available,
    Partial,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputActivityObservation {
    pub source_id: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub state: InputActivityState,
    pub counts: InputSignalCounts,
    pub reason: Option<String>,
    pub provenance: ActivityProvenance,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityProvenance {
    pub component_id: &'static str,
    pub component_version: &'static str,
    pub policy_version: Option<String>,
    pub configuration_id: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputActivityError {
    InvalidSource,
    InvalidWindow,
    InvalidTimestamp,
    SignalOutsideCurrentWindow,
}

impl std::fmt::Display for InputActivityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSource => "input activity source identifier is invalid",
            Self::InvalidWindow => "input activity window is outside its configured bounds",
            Self::InvalidTimestamp => "input activity timestamps must be positive and monotonic",
            Self::SignalOutsideCurrentWindow => {
                "input signal is outside the active aggregation window"
            }
        })
    }
}

impl std::error::Error for InputActivityError {}

/// Aggregates only event counts. Call `advance` from a separate sampling
/// timer even when there are no input events; an empty, observed window is
/// distinct from an unavailable hook or a missing timer heartbeat.
pub struct InputActivityAccumulator {
    source_id: String,
    window_ns: u64,
    window_start_ns: u64,
    last_signal_ns: Option<u64>,
    counts: InputSignalCounts,
    accepted_events: u32,
}

impl InputActivityAccumulator {
    pub fn new(
        source_id: &str,
        window_start_ns: u64,
        window_ns: u64,
    ) -> Result<Self, InputActivityError> {
        validate_source(source_id)?;
        if !(1_000_000_000..=MAX_WINDOW_NS).contains(&window_ns) {
            return Err(InputActivityError::InvalidWindow);
        }
        if window_start_ns == 0 {
            return Err(InputActivityError::InvalidTimestamp);
        }
        Ok(Self {
            source_id: source_id.to_owned(),
            window_ns,
            window_start_ns,
            last_signal_ns: None,
            counts: InputSignalCounts::default(),
            accepted_events: 0,
        })
    }

    pub fn record_signal(
        &mut self,
        kind: InputSignalKind,
        timestamp_ns: u64,
    ) -> Result<(), InputActivityError> {
        let end = self.window_start_ns.saturating_add(self.window_ns);
        if timestamp_ns == 0 || self.last_signal_ns.is_some_and(|last| timestamp_ns < last) {
            return Err(InputActivityError::InvalidTimestamp);
        }
        if timestamp_ns < self.window_start_ns || timestamp_ns >= end {
            return Err(InputActivityError::SignalOutsideCurrentWindow);
        }
        self.last_signal_ns = Some(timestamp_ns);
        if self.accepted_events >= MAX_EVENTS_PER_WINDOW {
            self.counts.dropped_events = self.counts.dropped_events.saturating_add(1);
            return Ok(());
        }
        self.accepted_events += 1;
        let counter = match kind {
            InputSignalKind::KeyPress => &mut self.counts.key_presses,
            InputSignalKind::PointerMove => &mut self.counts.pointer_moves,
            InputSignalKind::PointerClick => &mut self.counts.pointer_clicks,
            InputSignalKind::Scroll => &mut self.counts.scroll_events,
        };
        *counter = counter.saturating_add(1);
        Ok(())
    }

    /// Close the current fixed-size window. A delay of multiple windows emits
    /// one bounded unavailable interval for the missed heartbeat range rather
    /// than allocating an unbounded list of empty windows.
    pub fn advance(
        &mut self,
        now_ns: u64,
    ) -> Result<Vec<InputActivityObservation>, InputActivityError> {
        if now_ns == 0 || now_ns < self.window_start_ns {
            return Err(InputActivityError::InvalidTimestamp);
        }
        let current_end = self.window_start_ns.saturating_add(self.window_ns);
        if now_ns < current_end {
            return Ok(Vec::new());
        }

        let windows_elapsed = (now_ns - self.window_start_ns) / self.window_ns;
        let next_start = self
            .window_start_ns
            .saturating_add(windows_elapsed.saturating_mul(self.window_ns));
        let state = if self.counts.dropped_events > 0 {
            InputActivityState::Partial
        } else {
            InputActivityState::Available
        };
        let mut output = Vec::with_capacity(2);
        output.push(InputActivityObservation {
            source_id: self.source_id.clone(),
            started_at_ns: self.window_start_ns,
            ended_at_ns: current_end,
            state,
            counts: self.counts,
            reason: (self.counts.dropped_events > 0)
                .then(|| "input event rate exceeded the per-window bound".to_owned()),
            provenance: input_provenance(),
        });

        if next_start > current_end {
            output.push(unavailable_input_observation(
                &self.source_id,
                current_end,
                next_start,
                "input activity heartbeat was not observed for one or more windows",
            ));
        }
        self.window_start_ns = next_start;
        self.last_signal_ns = None;
        self.counts = InputSignalCounts::default();
        self.accepted_events = 0;
        Ok(output)
    }

    /// Record a permission loss or native-hook failure as an explicit gap.
    /// A fresh timer origin begins at `ended_at_ns` after this observation.
    pub fn mark_unavailable(
        &mut self,
        ended_at_ns: u64,
        reason: &str,
    ) -> Result<InputActivityObservation, InputActivityError> {
        if ended_at_ns <= self.window_start_ns
            || self
                .last_signal_ns
                .is_some_and(|last_signal| ended_at_ns < last_signal)
        {
            return Err(InputActivityError::InvalidTimestamp);
        }
        let observation = unavailable_input_observation(
            &self.source_id,
            self.window_start_ns,
            ended_at_ns,
            reason,
        );
        self.window_start_ns = ended_at_ns;
        self.last_signal_ns = None;
        self.counts = InputSignalCounts::default();
        self.accepted_events = 0;
        Ok(observation)
    }
}

fn validate_source(source_id: &str) -> Result<(), InputActivityError> {
    if source_id.is_empty()
        || source_id.len() > MAX_SOURCE_ID_BYTES
        || source_id.chars().any(char::is_control)
    {
        return Err(InputActivityError::InvalidSource);
    }
    Ok(())
}

fn input_provenance() -> ActivityProvenance {
    ActivityProvenance {
        component_id: COMPONENT_ID,
        component_version: env!("CARGO_PKG_VERSION"),
        policy_version: None,
        configuration_id: "input-count-window-v1",
    }
}

fn unavailable_input_observation(
    source_id: &str,
    started_at_ns: u64,
    ended_at_ns: u64,
    reason: &str,
) -> InputActivityObservation {
    InputActivityObservation {
        source_id: source_id.to_owned(),
        started_at_ns,
        ended_at_ns,
        state: InputActivityState::Unavailable,
        counts: InputSignalCounts::default(),
        reason: Some(bounded_reason(reason)),
        provenance: input_provenance(),
    }
}

fn bounded_reason(reason: &str) -> String {
    let mut output = String::new();
    for character in reason.chars() {
        if output.len().saturating_add(character.len_utf8()) > MAX_REASON_BYTES {
            break;
        }
        output.push(character);
    }
    output
}

// ---- Process risk ---------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRule {
    pub id: String,
    /// Exact executable basenames only: no paths, arguments, globbing, or
    /// browser/contest-specific behavior.
    pub executable_names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRiskPolicy {
    version: String,
    rules_by_name: HashMap<String, String>,
}

impl ProcessRiskPolicy {
    pub fn new(version: &str, rules: &[ProcessRule]) -> Result<Self, ProcessRiskError> {
        if version.is_empty()
            || version.len() > MAX_POLICY_VERSION_BYTES
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || rules.is_empty()
            || rules.len() > MAX_PROCESS_RULES
        {
            return Err(ProcessRiskError::InvalidPolicy);
        }
        let mut rule_ids = std::collections::HashSet::new();
        let mut rules_by_name = HashMap::new();
        for rule in rules {
            if !valid_identifier(&rule.id, 64)
                || !rule_ids.insert(rule.id.to_ascii_lowercase())
                || rule.executable_names.is_empty()
                || rule.executable_names.len() > MAX_PROCESS_ENTRIES
            {
                return Err(ProcessRiskError::InvalidPolicy);
            }
            for name in &rule.executable_names {
                let normalized = normalize_executable_name(name)?;
                if rules_by_name
                    .insert(normalized, rule.id.to_owned())
                    .is_some()
                {
                    return Err(ProcessRiskError::DuplicateExecutableRule);
                }
                if rules_by_name.len() > MAX_PROCESS_RULES * 16 {
                    return Err(ProcessRiskError::InvalidPolicy);
                }
            }
        }
        Ok(Self {
            version: version.to_owned(),
            rules_by_name,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRiskState {
    Detected,
    NotDetected,
    Partial,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRiskMatch {
    pub rule_id: String,
    /// Basename is present only for policy matches. Unmatched process names
    /// are discarded and never included in the observation.
    pub executable_name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRiskObservation {
    pub source_id: &'static str,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub captured_at_ns: u64,
    pub state: ProcessRiskState,
    pub matches: Vec<ProcessRiskMatch>,
    pub truncated_count: u32,
    pub reason: Option<String>,
    pub provenance: ActivityProvenance,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessRiskError {
    InvalidPolicy,
    DuplicateExecutableRule,
    InvalidProcessName,
    InvalidTimestamp,
}

impl std::fmt::Display for ProcessRiskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidPolicy => "host process risk policy is invalid or exceeds bounds",
            Self::DuplicateExecutableRule => "host process rules contain a duplicate executable",
            Self::InvalidProcessName => "process executable basename is invalid",
            Self::InvalidTimestamp => "process snapshot timestamp is invalid or not monotonic",
        })
    }
}

impl std::error::Error for ProcessRiskError {}

#[derive(Default)]
pub struct ProcessRiskEvaluator {
    last_captured_at_ns: Option<u64>,
}

impl ProcessRiskEvaluator {
    /// Evaluate only basenames against the current host policy. No path,
    /// process arguments, window title, PID, or unflagged executable name is
    /// retained in the returned observation.
    pub fn observe(
        &mut self,
        captured_at_ns: u64,
        executable_names: &[String],
        policy: &ProcessRiskPolicy,
    ) -> Result<ProcessRiskObservation, ProcessRiskError> {
        if captured_at_ns == 0
            || self
                .last_captured_at_ns
                .is_some_and(|last| captured_at_ns <= last)
        {
            return Err(ProcessRiskError::InvalidTimestamp);
        }
        self.last_captured_at_ns = Some(captured_at_ns);
        let examined = executable_names.len().min(MAX_PROCESS_ENTRIES);
        let mut matches = Vec::with_capacity(MAX_RULE_MATCHES);
        let mut truncated_count = executable_names
            .len()
            .saturating_sub(examined)
            .min(u32::MAX as usize) as u32;
        for name in executable_names.iter().take(examined) {
            let normalized = normalize_executable_name(name)?;
            let Some(rule_id) = policy.rules_by_name.get(&normalized) else {
                continue;
            };
            if matches.len() == MAX_RULE_MATCHES {
                truncated_count = truncated_count.saturating_add(1);
                continue;
            }
            matches.push(ProcessRiskMatch {
                rule_id: rule_id.clone(),
                executable_name: normalized,
            });
        }
        let state = if truncated_count > 0 {
            ProcessRiskState::Partial
        } else if matches.is_empty() {
            ProcessRiskState::NotDetected
        } else {
            ProcessRiskState::Detected
        };
        Ok(ProcessRiskObservation {
            source_id: PROCESS_SOURCE_ID,
            started_at_ns: captured_at_ns,
            ended_at_ns: captured_at_ns,
            captured_at_ns,
            state,
            matches,
            truncated_count,
            reason: (truncated_count > 0)
                .then(|| "process snapshot or match list exceeded its bound".to_owned()),
            provenance: ActivityProvenance {
                component_id: COMPONENT_ID,
                component_version: env!("CARGO_PKG_VERSION"),
                policy_version: Some(policy.version.clone()),
                configuration_id: "process-risk-exact-basename-v1",
            },
        })
    }

    pub fn unavailable(
        &mut self,
        captured_at_ns: u64,
        policy_version: Option<&str>,
        reason: &str,
    ) -> Result<ProcessRiskObservation, ProcessRiskError> {
        if captured_at_ns == 0
            || self
                .last_captured_at_ns
                .is_some_and(|last| captured_at_ns <= last)
        {
            return Err(ProcessRiskError::InvalidTimestamp);
        }
        self.last_captured_at_ns = Some(captured_at_ns);
        Ok(ProcessRiskObservation {
            source_id: PROCESS_SOURCE_ID,
            started_at_ns: captured_at_ns,
            ended_at_ns: captured_at_ns,
            captured_at_ns,
            state: ProcessRiskState::Unavailable,
            matches: Vec::new(),
            truncated_count: 0,
            reason: Some(bounded_reason(reason)),
            provenance: ActivityProvenance {
                component_id: COMPONENT_ID,
                component_version: env!("CARGO_PKG_VERSION"),
                policy_version: policy_version.map(str::to_owned),
                configuration_id: "process-risk-exact-basename-v1",
            },
        })
    }
}

fn valid_identifier(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn normalize_executable_name(name: &str) -> Result<String, ProcessRiskError> {
    if name.is_empty()
        || name.len() > MAX_PROCESS_NAME_BYTES
        || name.chars().any(char::is_control)
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._- ".contains(&byte))
    {
        return Err(ProcessRiskError::InvalidProcessName);
    }
    Ok(name.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> ProcessRiskPolicy {
        ProcessRiskPolicy::new(
            "contest-policy-3",
            &[ProcessRule {
                id: "restricted-app".into(),
                executable_names: vec!["RemoteTool.EXE".into()],
            }],
        )
        .unwrap()
    }

    #[test]
    fn input_windows_store_only_counts_and_explicit_states() {
        let mut detector =
            InputActivityAccumulator::new("input:local", 1_000_000_000, 2_000_000_000).unwrap();
        detector
            .record_signal(InputSignalKind::KeyPress, 1_100_000_000)
            .unwrap();
        detector
            .record_signal(InputSignalKind::PointerMove, 1_200_000_000)
            .unwrap();
        detector
            .record_signal(InputSignalKind::PointerClick, 1_300_000_000)
            .unwrap();
        let events = detector.advance(3_000_000_000).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, InputActivityState::Available);
        assert_eq!(events[0].counts.key_presses, 1);
        assert_eq!(events[0].counts.pointer_moves, 1);
        assert_eq!(events[0].counts.pointer_clicks, 1);
        let json = serde_json::to_value(&events[0]).unwrap();
        let serialized = json.to_string();
        assert!(!serialized.contains("RemoteTool"));
        assert!(!serialized.contains("coordinates"));
        assert!(!serialized.contains("keyCode"));
    }

    #[test]
    fn input_hook_loss_and_missed_heartbeats_are_not_reported_as_quiet() {
        let mut detector = InputActivityAccumulator::new("input:local", 1, 2_000_000_000).unwrap();
        let unavailable = detector
            .mark_unavailable(3_000_000_001, "permission denied")
            .unwrap();
        assert_eq!(unavailable.state, InputActivityState::Unavailable);
        let missed = detector.advance(9_000_000_001).unwrap();
        assert_eq!(missed.len(), 2);
        assert_eq!(missed[0].state, InputActivityState::Available);
        assert_eq!(missed[1].state, InputActivityState::Unavailable);
    }

    #[test]
    fn process_risk_is_host_policy_driven_and_discards_unmatched_names() {
        let mut evaluator = ProcessRiskEvaluator::default();
        let result = evaluator
            .observe(
                10,
                &["calculator.exe".into(), "RemoteTool.EXE".into()],
                &policy(),
            )
            .unwrap();
        assert_eq!(result.state, ProcessRiskState::Detected);
        assert_eq!(result.source_id, PROCESS_SOURCE_ID);
        assert_eq!(result.started_at_ns, result.ended_at_ns);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].rule_id, "restricted-app");
        assert_eq!(result.matches[0].executable_name, "remotetool.exe");
        assert_eq!(
            result.provenance.policy_version.as_deref(),
            Some("contest-policy-3")
        );
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("calculator.exe"));
    }

    #[test]
    fn no_policy_match_does_not_claim_process_snapshot_is_safe() {
        let mut evaluator = ProcessRiskEvaluator::default();
        let result = evaluator
            .observe(10, &["browser.exe".into()], &policy())
            .unwrap();
        assert_eq!(result.state, ProcessRiskState::NotDetected);
        assert!(result.matches.is_empty());
    }

    #[test]
    fn process_policy_and_snapshot_bounds_fail_closed() {
        assert_eq!(
            ProcessRiskPolicy::new(
                "v1",
                &[
                    ProcessRule {
                        id: "one".into(),
                        executable_names: vec!["Tool.EXE".into()]
                    },
                    ProcessRule {
                        id: "two".into(),
                        executable_names: vec!["tool.exe".into()]
                    },
                ],
            )
            .unwrap_err(),
            ProcessRiskError::DuplicateExecutableRule
        );
        assert_eq!(
            normalize_executable_name("/Users/person/Tool.exe"),
            Err(ProcessRiskError::InvalidProcessName)
        );
        let mut evaluator = ProcessRiskEvaluator::default();
        let names = vec!["other.exe".to_owned(); MAX_PROCESS_ENTRIES + 1];
        let result = evaluator.observe(10, &names, &policy()).unwrap();
        assert_eq!(result.state, ProcessRiskState::Partial);
        assert_eq!(result.truncated_count, 1);
        assert!(result.matches.is_empty());
    }

    #[test]
    fn unavailable_process_backend_has_explicit_provenance_and_monotonic_time() {
        let mut evaluator = ProcessRiskEvaluator::default();
        let result = evaluator
            .unavailable(10, Some("contest-policy-3"), "access denied")
            .unwrap();
        assert_eq!(result.state, ProcessRiskState::Unavailable);
        assert_eq!(
            result.provenance.policy_version.as_deref(),
            Some("contest-policy-3")
        );
        assert!(matches!(
            evaluator.unavailable(10, None, "restart"),
            Err(ProcessRiskError::InvalidTimestamp)
        ));
    }
}
