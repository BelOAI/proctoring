//! Bounded macOS process-name snapshots for policy-driven risk observations.
//!
//! The public AppKit Launch Services API exposes GUI applications only, so
//! every successful observation is explicitly partial. The snapshot is capped
//! and only policy matches are persisted; unmatched names are discarded.

use crate::macos_capture::MacCaptureEngine;
use proctoring_analysis_runtime::activity::{
    ProcessRiskEvaluator, ProcessRiskObservation, ProcessRiskPolicy, ProcessRiskState, ProcessRule,
};
use proctoring_client_core::Journal;
use proctoring_contracts::ProcessRiskPolicySpec;
use std::{
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn snapshot_macos_processes() -> Result<crate::macos_capture::MacProcessSnapshot, String> {
    MacCaptureEngine::process_snapshot().map_err(|error| error.to_string())
}

fn mark_partial(observation: &mut ProcessRiskObservation, incomplete: bool) {
    observation.state = ProcessRiskState::Partial;
    observation.truncated_count = observation.truncated_count.saturating_add(1);
    observation.reason = Some(if incomplete {
        "macOS Launch Services snapshot omitted background/non-GUI applications and also omitted applications without an executable basename or beyond its bound".into()
    } else {
        "macOS Launch Services snapshot is partial because it omits background and non-GUI processes".into()
    });
}

pub(crate) struct MacProcessRiskWorker {
    stop: Option<mpsc::SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl MacProcessRiskWorker {
    pub(crate) fn start(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
        policy_spec: Option<ProcessRiskPolicySpec>,
        unavailable_reason: Option<String>,
    ) -> Self {
        let (stop, stopped) = mpsc::sync_channel(1);
        let fallback_journal = Arc::clone(&journal);
        let worker = thread::Builder::new()
            .name("proctoring-macos-process-risk".into())
            .spawn(move || {
                let mut evaluator = ProcessRiskEvaluator::default();
                let Some(spec) = policy_spec else {
                    append_unavailable(
                        &journal,
                        &mut evaluator,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        None,
                        unavailable_reason
                            .as_deref()
                            .unwrap_or("host process-risk policy is not authorized or configured"),
                    );
                    return;
                };
                if !(30..=3600).contains(&spec.snapshot_interval_secs) {
                    append_unavailable(
                        &journal,
                        &mut evaluator,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        Some(&spec.version),
                        "host process-risk cadence is outside the supported bound",
                    );
                    return;
                }
                let rules: Vec<ProcessRule> = spec
                    .rules
                    .iter()
                    .map(|rule| ProcessRule {
                        id: rule.id.clone(),
                        executable_names: rule.executable_names.clone(),
                    })
                    .collect();
                let policy = match ProcessRiskPolicy::new(&spec.version, &rules) {
                    Ok(policy) => policy,
                    Err(_) => {
                        append_unavailable(
                            &journal,
                            &mut evaluator,
                            session_id,
                            timeline_offset_ms,
                            capture_origin_ns,
                            Some(&spec.version),
                            "host process-risk policy failed local validation",
                        );
                        return;
                    }
                };
                let cadence = Duration::from_secs(spec.snapshot_interval_secs as u64);
                let sampler_origin = Instant::now();
                loop {
                    if !crate::analysis_budget::lightweight() {
                        match stopped.recv_timeout(Duration::from_millis(500)) {
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            _ => break,
                        }
                    }
                    let timestamp_ns = capture_origin_ns.saturating_add(
                        sampler_origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    );
                    let timestamp_ns = timestamp_ns.max(capture_origin_ns).max(1);
                    let observation = match snapshot_macos_processes() {
                        Ok(snapshot) => {
                            match evaluator.observe(timestamp_ns, &snapshot.names, &policy) {
                                Ok(mut observation) => {
                                    // NSWorkspace exposes Launch Services applications, not all
                                    // background or non-GUI processes. Never claim complete coverage.
                                    mark_partial(
                                        &mut observation,
                                        snapshot.incomplete || !snapshot.partial,
                                    );
                                    observation
                                }
                                Err(_) => match evaluator.unavailable(
                                    timestamp_ns.saturating_add(1),
                                    Some(&spec.version),
                                    "macOS process snapshot could not be evaluated",
                                ) {
                                    Ok(observation) => observation,
                                    Err(_) => break,
                                },
                            }
                        }
                        Err(reason) => {
                            match evaluator.unavailable(timestamp_ns, Some(&spec.version), &reason)
                            {
                                Ok(observation) => observation,
                                Err(_) => break,
                            }
                        }
                    };
                    if let Err(error) = append_event(
                        &journal,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        &observation,
                    ) {
                        tracing::warn!(%error, "could not persist macOS process-risk observation");
                    }
                    match stopped.recv_timeout(cadence) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            })
            .ok();
        if worker.is_none() {
            let mut evaluator = ProcessRiskEvaluator::default();
            append_unavailable(
                &fallback_journal,
                &mut evaluator,
                session_id,
                timeline_offset_ms,
                capture_origin_ns,
                None,
                "macOS process-risk worker could not start",
            );
        }
        Self {
            stop: worker.as_ref().map(|_| stop),
            worker,
        }
    }
}

impl Drop for MacProcessRiskWorker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn append_unavailable(
    journal: &Arc<Mutex<Journal>>,
    evaluator: &mut ProcessRiskEvaluator,
    session_id: Uuid,
    timeline_offset_ms: i64,
    capture_origin_ns: u64,
    policy_version: Option<&str>,
    reason: &str,
) {
    if let Ok(observation) = evaluator.unavailable(capture_origin_ns.max(1), policy_version, reason)
    {
        if let Err(error) = append_event(
            journal,
            session_id,
            timeline_offset_ms,
            capture_origin_ns,
            &observation,
        ) {
            tracing::warn!(%error, "could not persist macOS process-risk unavailable state");
        }
    }
}

fn append_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ms: i64,
    capture_origin_ns: u64,
    observation: &ProcessRiskObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let elapsed_ms = observation
        .captured_at_ns
        .saturating_sub(capture_origin_ns)
        .checked_div(1_000_000)
        .unwrap_or(0)
        .min(i64::MAX as u64) as i64;
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(
            session_id,
            "analysis.process_risk",
            timeline_offset_ms
                .saturating_add(elapsed_ms)
                .saturating_add(1)
                .max(1),
            &payload,
        )
        .map(|_| ())
        .map_err(|error| format!("could not persist macOS process-risk observation: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_api_snapshot_is_always_reported_partial() {
        let policy = ProcessRiskPolicy::new(
            "test-policy",
            &[ProcessRule {
                id: "rule-1".into(),
                executable_names: vec!["allowed-app".into()],
            }],
        )
        .unwrap();
        let mut evaluator = ProcessRiskEvaluator::default();
        let mut observation = evaluator
            .observe(
                1,
                &["allowed-app".into(), "unmatched-secret".into()],
                &policy,
            )
            .unwrap();
        mark_partial(&mut observation, false);
        assert_eq!(observation.state, ProcessRiskState::Partial);
        assert_eq!(observation.matches.len(), 1);
        assert_eq!(observation.matches[0].executable_name, "allowed-app");
        let serialized = serde_json::to_string(&observation).unwrap();
        assert!(!serialized.contains("unmatched-secret"));
    }
}
