//! Session-bound live-viewing rules shared by all native recording entry points.
use crate::{auth, participant_error::ParticipantError};
use proctoring_client_core::FailureReason;
use proctoring_contracts::{LiveMediaSource, SessionCapabilities};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordingPolicy {
    pub session_id: Uuid,
    #[serde(default)]
    pub device_policy: proctoring_contracts::DevicePolicy,
    pub version: u32,
    pub required: bool,
    pub can_publish: bool,
    pub allowed_sources: Vec<LiveMediaSource>,
}

/// Only a previously reviewed input may disappear. Newly discovered inputs
/// require a new inventory review. Display selection is checked separately.
pub(crate) fn reconcile_inputs<'a>(
    kind: &str,
    reviewed: impl Iterator<Item = &'a str>,
    usable: impl Iterator<Item = &'a str>,
    required: bool,
    strict: bool,
) -> Result<Vec<String>, ParticipantError> {
    use std::collections::BTreeSet;
    let reviewed = reviewed.collect::<BTreeSet<_>>();
    let usable = usable.collect::<BTreeSet<_>>();
    if reviewed.len() > 32
        || reviewed.iter().any(|id| id.is_empty() || id.len() > 2048)
        || !usable.is_subset(&reviewed)
        || (strict && reviewed != usable)
        || (required && usable.is_empty())
    {
        return Err(ParticipantError::new(
            FailureReason::DevicesChanged,
            format!("Check the available {kind} devices and refresh the list before starting."),
        ));
    }
    Ok(reviewed
        .difference(&usable)
        .map(|id| crate::capture::device_source_id(kind, id))
        .collect())
}

pub(crate) fn report_skipped(
    journal: &std::sync::Mutex<proctoring_client_core::Journal>,
    session: Uuid,
    skipped: &[String],
) -> Result<(), String> {
    if skipped.is_empty() {
        return Ok(());
    }
    let details = serde_json::json!({"sourceIds":skipped,"reason":"unavailable_at_preflight"});
    journal
        .lock()
        .map_err(|_| "Local evidence is unavailable.")?
        .append_event_next(
            session,
            "capture.input_skipped",
            crate::unix_time()?.saturating_mul(1000),
            details.to_string().as_bytes(),
        )
        .map_err(|_| "Could not record the unavailable devices.".to_string())?;
    Ok(())
}

impl RecordingPolicy {
    pub fn from_capabilities(capabilities: &SessionCapabilities) -> Result<Self, String> {
        let policy = &capabilities.live_media_policy;
        let can_publish = capabilities
            .allowed_operations
            .iter()
            .any(|scope| scope == "live:publish");
        if policy.required && !can_publish {
            return Err(
                "This session requires live viewing but its server policy does not authorize it."
                    .into(),
            );
        }
        Ok(Self {
            session_id: capabilities.session_id,
            device_policy: capabilities.device_policy,
            version: policy.version,
            required: policy.required,
            can_publish,
            allowed_sources: if can_publish {
                policy.allowed_sources.clone()
            } else {
                Vec::new()
            },
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PolicyStatus {
    pub policy: RecordingPolicy,
    pub online: bool,
}

pub(crate) struct LiveSettings {
    pub policy: RecordingPolicy,
    pub enabled: bool,
}

async fn resolve(session_id: Uuid) -> Result<PolicyStatus, ParticipantError> {
    let key = format!("live-policy:{session_id}");
    match auth::session_capabilities_result(session_id).await {
        Ok(capabilities) => {
            let policy = RecordingPolicy::from_capabilities(&capabilities)?;
            if let Ok(data) = serde_json::to_string(&policy) {
                let unchanged = auth::read_keyring_entry(&key)
                    .is_ok_and(|cached| cached.as_deref() == Some(&data));
                if !unchanged && auth::write_keyring_entry(&key, &data).is_err() {
                    tracing::warn!(%session_id, "could not cache verified live-viewing policy");
                }
            }
            Ok(PolicyStatus {
                policy,
                online: true,
            })
        }
        Err(failure) if failure.unavailable => {
            let cached = auth::read_keyring_entry(&key)?
                .filter(|data| data.len() <= 1024)
                .and_then(|data| serde_json::from_str::<RecordingPolicy>(&data).ok())
                .filter(|policy| policy.session_id == session_id)
                .ok_or_else(|| {
                    ParticipantError::new(FailureReason::PolicyUnavailable, failure.message)
                })?;
            Ok(PolicyStatus {
                policy: cached,
                online: false,
            })
        }
        Err(failure) => {
            let _ = auth::delete_keyring_entry(&key);
            Err(failure.message.into())
        }
    }
}

#[tauri::command]
pub(crate) async fn recording_policy(session_id: Uuid) -> Result<PolicyStatus, ParticipantError> {
    resolve(session_id).await
}

pub(crate) async fn check_start(
    session_id: Uuid,
    all_sources: bool,
    enabled: bool,
    expected: Option<&RecordingPolicy>,
) -> Result<LiveSettings, ParticipantError> {
    validate_start(resolve(session_id).await?, all_sources, enabled, expected)
}

fn validate_start(
    status: PolicyStatus,
    all_sources: bool,
    enabled: bool,
    expected: Option<&RecordingPolicy>,
) -> Result<LiveSettings, ParticipantError> {
    let policy = status.policy;
    if (all_sources || expected.is_some()) && expected != Some(&policy) {
        return Err(ParticipantError::new(
            FailureReason::PolicyChanged,
            "Review the current session rules before starting recording.",
        ));
    }
    if policy.required {
        if !status.online {
            return Err(ParticipantError::new(
                FailureReason::PolicyUnavailable,
                "Connect to the server before starting this mandatory live-viewing session.",
            ));
        }
        if !enabled || !all_sources {
            return Err(ParticipantError::new(
                FailureReason::LiveRequired,
                "This session requires live viewing of its permitted recording sources.",
            ));
        }
    }
    Ok(LiveSettings {
        enabled: enabled && policy.can_publish,
        policy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissive_recheck_only_omits_unavailable_inputs_above_the_minimum() {
        let run = |actual: &[&str], required, strict| {
            reconcile_inputs(
                "camera",
                ["a", "b"].into_iter(),
                actual.iter().copied(),
                required,
                strict,
            )
        };
        assert!(run(&["a", "b"], true, true).unwrap().is_empty());
        assert!(run(&["a"], true, true).is_err());
        assert_eq!(
            run(&["a"], true, false).unwrap(),
            vec![crate::capture::device_source_id("camera", "b")]
        );
        assert!(run(&[], true, false).is_err());
        assert!(run(&["a", "c"], false, false).is_err());
        assert_eq!(run(&[], false, false).unwrap().len(), 2);
    }

    fn policy(required: bool) -> RecordingPolicy {
        RecordingPolicy {
            session_id: Uuid::new_v4(),
            device_policy: Default::default(),
            version: 1,
            required,
            can_publish: true,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::Camera],
        }
    }

    #[test]
    fn mandatory_start_requires_online_verified_matching_policy_and_live_viewing() {
        let required = policy(true);
        let check = |online, all, enabled, expected| {
            validate_start(
                PolicyStatus {
                    policy: required.clone(),
                    online,
                },
                all,
                enabled,
                expected,
            )
        };
        assert!(check(false, true, true, Some(&required)).is_err());
        assert!(check(true, true, false, Some(&required)).is_err());
        assert!(check(true, false, true, None).is_err());
        assert!(check(true, true, true, None).is_err());
        let stale = RecordingPolicy {
            required: false,
            ..required.clone()
        };
        let another_session = RecordingPolicy {
            session_id: Uuid::new_v4(),
            ..required.clone()
        };
        assert!(check(true, true, true, Some(&stale)).is_err());
        assert!(check(true, true, true, Some(&another_session)).is_err());
        assert!(check(true, true, true, Some(&required)).unwrap().enabled);
    }

    #[test]
    fn voluntary_session_can_use_its_verified_policy_offline() {
        let optional = policy(false);
        let start = validate_start(
            PolicyStatus {
                policy: optional.clone(),
                online: false,
            },
            true,
            false,
            Some(&optional),
        )
        .unwrap();
        assert!(!start.enabled);
    }
}
