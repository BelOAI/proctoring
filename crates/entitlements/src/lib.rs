//! Trusted host-side builder for participant OIDC entitlements.
//!
//! This crate does not evaluate eligibility or retention policy. Its caller
//! must first resolve the authenticated OIDC subject, selected recording's
//! authorized collection, recording deadline, retention deadline, capture
//! policy, and allowed operations from trusted host state. The builder checks
//! those values and derives the upload deadline; it has no upload-deadline
//! input, so a client cannot extend that boundary through this API.

use proctoring_contracts::{DevicePolicy, LiveMediaPolicy, LiveMediaSource};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

pub const PROCTORING_CLAIM_SCHEMA_VERSION: u32 = 1;
pub const UPLOAD_GRACE_SECONDS: i64 = 7 * 24 * 60 * 60;

const MAX_SUBJECT_BYTES: usize = 256;
const MAX_ENTITLEMENT_ID_BYTES: usize = 128;
const MAX_HOST_REFERENCE_BYTES: usize = 256;
pub const MAX_PROCESS_RISK_POLICY_JSON_BYTES: usize = 2_048;
const REQUIRED_PARTICIPANT_SCOPES: [&str; 3] =
    ["session:create", "session:write", "evidence:write"];
const OPTIONAL_PARTICIPANT_SCOPES: [&str; 2] = ["live:publish", "analysis:process-risk"];
const MAX_PROCESS_POLICY_VERSION_BYTES: usize = 64;
const MAX_PROCESS_RULES: usize = 128;
const MAX_PROCESS_RULE_ID_BYTES: usize = 64;
const MAX_PROCESS_NAMES_PER_RULE: usize = 4_096;
const MAX_PROCESS_NAME_BYTES: usize = 128;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProctoringClaim {
    pub schema_version: u32,
    pub entitlements: Vec<ParticipantEntitlement>,
}

/// Participant admission entitlement matching the toolkit server's wire
/// contract. Participant entitlements are collection-bound and deliberately
/// have no session ID because the toolkit server creates the session at
/// admission.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ParticipantEntitlement {
    pub id: String,
    pub kind: String,
    pub host_reference: Option<String>,
    pub session_id: Option<Uuid>,
    pub collection_id: Uuid,
    pub scopes: Vec<String>,
    pub capture_policy_version: u32,
    pub recording_deadline: i64,
    pub upload_deadline: i64,
    pub retention_deadline: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_risk_policy: Option<ProcessRiskPolicySpec>,
    /// Optional host-issued LiveKit source allowlist. Omission preserves the
    /// server's screen-share-only compatibility policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_media_policy: Option<LiveMediaPolicy>,
    #[serde(default, skip_serializing_if = "DevicePolicy::is_default")]
    pub device_policy: DevicePolicy,
    #[serde(
        default,
        skip_serializing_if = "proctoring_contracts::RecoveryPolicy::disabled"
    )]
    pub recovery_policy: proctoring_contracts::RecoveryPolicy,
}

/// Version-1 host-issued process-risk configuration. Names are exact
/// executable basenames; they cannot contain paths, arguments, or globs.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRiskPolicySpec {
    pub version: String,
    pub snapshot_interval_secs: u32,
    pub rules: Vec<ProcessRiskRule>,
}

impl ProcessRiskPolicySpec {
    pub fn serialized_size_bytes(&self) -> Result<usize, serde_json::Error> {
        serde_json::to_vec(self).map(|encoded| encoded.len())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRiskRule {
    pub id: String,
    pub executable_names: Vec<String>,
}

/// Host-owned values produced only after its identity, eligibility, and
/// retention checks have succeeded. This type intentionally has no
/// `upload_deadline` field.
#[derive(Clone, Debug)]
pub struct TrustedParticipantPolicy {
    pub subject: String,
    pub entitlement_id: String,
    /// Opaque host-side recording/stage mapping. Do not place names, emails,
    /// or other direct participant data here.
    pub host_reference: String,
    pub collection_id: Uuid,
    pub scopes: Vec<String>,
    pub capture_policy_version: u32,
    pub recording_deadline: i64,
    pub retention_deadline: i64,
    /// Optional host policy. Supplying it requires the matching
    /// `analysis:process-risk` operation scope.
    pub process_risk_policy: Option<ProcessRiskPolicySpec>,
    /// Optional source allowlist. Supplying one requires `live:publish`;
    /// optional media sources still require separate participant consent.
    pub live_media_policy: Option<LiveMediaPolicy>,
    pub device_policy: DevicePolicy,
    pub recovery_policy: proctoring_contracts::RecoveryPolicy,
}

/// A validated claim tied to the subject that the host resolved. `subject`
/// belongs in the JWT's standard `sub` claim; it is not duplicated in the
/// Hydra custom-claim object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubjectBoundProctoringClaim {
    pub subject: String,
    pub claim: ProctoringClaim,
}

impl SubjectBoundProctoringClaim {
    /// Ensure the Hydra subject received at consent is the same trusted host
    /// subject whose policy produced this claim.
    pub fn validate_authenticated_subject(
        &self,
        authenticated_subject: &str,
    ) -> Result<(), EntitlementBuildError> {
        if self.subject == authenticated_subject {
            Ok(())
        } else {
            Err(EntitlementBuildError::SubjectMismatch)
        }
    }

    /// Produce the custom claims object for Hydra's
    /// `session.access_token`. The host must ensure the signed token's `sub`
    /// equals `self.subject` before accepting the consent request.
    pub fn hydra_access_token_claims(&self) -> Value {
        json!({ "ext": { "proctoring": self.claim } })
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum EntitlementBuildError {
    #[error("OIDC subject must be non-empty and at most 256 bytes")]
    InvalidSubject,
    #[error("authenticated OIDC subject does not match the host-authorized subject")]
    SubjectMismatch,
    #[error("entitlement ID must be non-empty and at most 128 bytes")]
    InvalidEntitlementId,
    #[error("host reference must be non-empty and at most 256 bytes")]
    InvalidHostReference,
    #[error("capture policy version must be positive")]
    InvalidCapturePolicyVersion,
    #[error("recording deadline must be later than the trusted issuance time")]
    RecordingDeadlineElapsed,
    #[error("recording deadline is too large to derive the upload grace deadline")]
    UploadDeadlineOverflow,
    #[error("retention deadline must be at or after the derived upload deadline")]
    RetentionBeforeUploadDeadline,
    #[error("participant scopes must contain session:create, session:write, and evidence:write")]
    MissingRequiredScope,
    #[error("scope is not allowed for a participant entitlement: {0}")]
    DisallowedScope(String),
    #[error("participant entitlement contains a duplicate scope")]
    DuplicateScope,
    #[error("analysis:process-risk scope and process-risk policy must be supplied together")]
    ProcessRiskPolicyScopeMismatch,
    #[error("host process-risk policy is invalid or exceeds the version-1 bounds")]
    InvalidProcessRiskPolicy,
    #[error("live media policy is invalid or exceeds the version-1 bounds")]
    InvalidLiveMediaPolicy,
    #[error("live:publish scope and live media policy must be supplied together")]
    LiveMediaPolicyScopeMismatch,
}

/// Build one participant claim from host-authorized inputs.
///
/// `trusted_now` must come from the host server's clock. Call this only after
/// the host has validated `policy.subject` and made the eligibility and
/// retention decisions. Upload deadline is always
/// `recording_deadline + UPLOAD_GRACE_SECONDS`; it cannot be passed by a client
/// or overridden by a caller.
pub fn build_participant_entitlement(
    policy: TrustedParticipantPolicy,
    trusted_now: i64,
) -> Result<SubjectBoundProctoringClaim, EntitlementBuildError> {
    validate_text(&policy.subject, MAX_SUBJECT_BYTES)
        .map_err(|_| EntitlementBuildError::InvalidSubject)?;
    validate_text(&policy.entitlement_id, MAX_ENTITLEMENT_ID_BYTES)
        .map_err(|_| EntitlementBuildError::InvalidEntitlementId)?;
    validate_text(&policy.host_reference, MAX_HOST_REFERENCE_BYTES)
        .map_err(|_| EntitlementBuildError::InvalidHostReference)?;
    if policy.capture_policy_version == 0 {
        return Err(EntitlementBuildError::InvalidCapturePolicyVersion);
    }
    if policy.recording_deadline <= trusted_now {
        return Err(EntitlementBuildError::RecordingDeadlineElapsed);
    }
    let upload_deadline = policy
        .recording_deadline
        .checked_add(UPLOAD_GRACE_SECONDS)
        .ok_or(EntitlementBuildError::UploadDeadlineOverflow)?;
    if policy.retention_deadline < upload_deadline {
        return Err(EntitlementBuildError::RetentionBeforeUploadDeadline);
    }

    let mut scopes = policy.scopes;
    if scopes
        .iter()
        .any(|scope| !is_allowed_participant_scope(scope))
    {
        let scope = scopes
            .into_iter()
            .find(|scope| !is_allowed_participant_scope(scope))
            .unwrap_or_default();
        return Err(EntitlementBuildError::DisallowedScope(scope));
    }
    scopes.sort();
    if scopes.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(EntitlementBuildError::DuplicateScope);
    }
    if REQUIRED_PARTICIPANT_SCOPES
        .iter()
        .any(|required| !scopes.iter().any(|scope| scope == required))
    {
        return Err(EntitlementBuildError::MissingRequiredScope);
    }
    if scopes.iter().any(|scope| scope == "analysis:process-risk")
        != policy.process_risk_policy.is_some()
    {
        return Err(EntitlementBuildError::ProcessRiskPolicyScopeMismatch);
    }
    if let Some(process_risk_policy) = &policy.process_risk_policy {
        validate_process_risk_policy(process_risk_policy)?;
    }
    if policy.live_media_policy.is_some() && !scopes.iter().any(|scope| scope == "live:publish") {
        return Err(EntitlementBuildError::LiveMediaPolicyScopeMismatch);
    }
    if let Some(live_media_policy) = &policy.live_media_policy {
        validate_live_media_policy(live_media_policy)?;
    }

    Ok(SubjectBoundProctoringClaim {
        subject: policy.subject,
        claim: ProctoringClaim {
            schema_version: PROCTORING_CLAIM_SCHEMA_VERSION,
            entitlements: vec![ParticipantEntitlement {
                id: policy.entitlement_id,
                kind: "participant".into(),
                host_reference: Some(policy.host_reference),
                session_id: None,
                collection_id: policy.collection_id,
                scopes,
                capture_policy_version: policy.capture_policy_version,
                recording_deadline: policy.recording_deadline,
                upload_deadline,
                retention_deadline: policy.retention_deadline,
                process_risk_policy: policy.process_risk_policy,
                live_media_policy: policy.live_media_policy,
                device_policy: policy.device_policy,
                recovery_policy: policy.recovery_policy,
            }],
        },
    })
}

fn validate_text(value: &str, max_bytes: usize) -> Result<(), ()> {
    if value.trim().is_empty() || value.len() > max_bytes {
        Err(())
    } else {
        Ok(())
    }
}

fn is_allowed_participant_scope(scope: &str) -> bool {
    REQUIRED_PARTICIPANT_SCOPES.contains(&scope) || OPTIONAL_PARTICIPANT_SCOPES.contains(&scope)
}

fn validate_live_media_policy(policy: &LiveMediaPolicy) -> Result<(), EntitlementBuildError> {
    if policy.version == 0
        || policy.allowed_sources.is_empty()
        || policy.allowed_sources.len() > 4
        || !policy
            .allowed_sources
            .contains(&LiveMediaSource::ScreenShare)
        || policy
            .allowed_sources
            .iter()
            .enumerate()
            .any(|(index, source)| policy.allowed_sources[..index].contains(source))
    {
        return Err(EntitlementBuildError::InvalidLiveMediaPolicy);
    }
    Ok(())
}

fn validate_process_risk_policy(
    policy: &ProcessRiskPolicySpec,
) -> Result<(), EntitlementBuildError> {
    if !valid_policy_token(&policy.version, MAX_PROCESS_POLICY_VERSION_BYTES)
        || !(30..=3600).contains(&policy.snapshot_interval_secs)
        || policy.rules.is_empty()
        || policy.rules.len() > MAX_PROCESS_RULES
        || !matches!(policy.serialized_size_bytes(), Ok(size) if size <= MAX_PROCESS_RISK_POLICY_JSON_BYTES)
    {
        return Err(EntitlementBuildError::InvalidProcessRiskPolicy);
    }

    let mut rule_ids = std::collections::HashSet::new();
    let mut executable_names = std::collections::HashSet::new();
    for rule in &policy.rules {
        if !valid_policy_token(&rule.id, MAX_PROCESS_RULE_ID_BYTES)
            || !rule_ids.insert(rule.id.to_ascii_lowercase())
            || rule.executable_names.is_empty()
            || rule.executable_names.len() > MAX_PROCESS_NAMES_PER_RULE
        {
            return Err(EntitlementBuildError::InvalidProcessRiskPolicy);
        }
        for name in &rule.executable_names {
            if !valid_executable_basename(name)
                || !executable_names.insert(name.to_ascii_lowercase())
            {
                return Err(EntitlementBuildError::InvalidProcessRiskPolicy);
            }
        }
    }
    Ok(())
}

fn valid_policy_token(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn valid_executable_basename(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PROCESS_NAME_BYTES
        && value != "."
        && value != ".."
        && !value.chars().any(char::is_control)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._- ".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> TrustedParticipantPolicy {
        TrustedParticipantPolicy {
            subject: "oidc-subject-123".into(),
            entitlement_id: "entitlement-opaque-1".into(),
            host_reference: "host-recording-map-42".into(),
            collection_id: Uuid::from_u128(42),
            scopes: vec![
                "evidence:write".into(),
                "session:write".into(),
                "session:create".into(),
            ],
            capture_policy_version: 3,
            recording_deadline: 1_900_000_000,
            retention_deadline: 1_900_000_000 + UPLOAD_GRACE_SECONDS + 60,
            process_risk_policy: None,
            live_media_policy: None,
            device_policy: Default::default(),
            recovery_policy: Default::default(),
        }
    }

    fn process_risk_policy() -> ProcessRiskPolicySpec {
        ProcessRiskPolicySpec {
            version: "host-policy-2026-01".into(),
            snapshot_interval_secs: 60,
            rules: vec![ProcessRiskRule {
                id: "rule-1".into(),
                executable_names: vec!["example-tool.exe".into()],
            }],
        }
    }

    #[test]
    fn derives_upload_deadline_and_emits_server_compatible_hydra_claim() {
        let bound = build_participant_entitlement(policy(), 1_800_000_000).unwrap();
        let entitlement = &bound.claim.entitlements[0];
        assert_eq!(bound.subject, "oidc-subject-123");
        assert_eq!(
            bound.validate_authenticated_subject("oidc-subject-123"),
            Ok(())
        );
        assert_eq!(
            bound.validate_authenticated_subject("different-subject"),
            Err(EntitlementBuildError::SubjectMismatch)
        );
        assert_eq!(bound.claim.schema_version, 1);
        assert_eq!(entitlement.kind, "participant");
        assert_eq!(entitlement.collection_id, Uuid::from_u128(42));
        assert_eq!(
            entitlement.host_reference.as_deref(),
            Some("host-recording-map-42")
        );
        assert_eq!(entitlement.session_id, None);
        assert_eq!(
            entitlement.upload_deadline,
            entitlement.recording_deadline + 7 * 24 * 60 * 60
        );
        let value = bound.hydra_access_token_claims();
        assert_eq!(value["ext"]["proctoring"]["schema_version"], 1);
        assert_eq!(
            value["ext"]["proctoring"]["entitlements"][0]["upload_deadline"],
            entitlement.upload_deadline
        );
        assert!(
            value.get("sub").is_none(),
            "Hydra owns the token subject claim"
        );
    }

    #[test]
    fn rejects_invalid_identity_targets_and_capture_policy() {
        let mut invalid = policy();
        invalid.subject = "  ".into();
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidSubject)
        );

        let mut invalid = policy();
        invalid.host_reference = "".into();
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidHostReference)
        );

        let mut invalid = policy();
        invalid.capture_policy_version = 0;
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidCapturePolicyVersion)
        );
    }

    #[test]
    fn rejects_stale_deadlines_and_retention_that_cannot_cover_uploads() {
        let mut invalid = policy();
        invalid.recording_deadline = 1_800_000_000;
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::RecordingDeadlineElapsed)
        );

        let mut invalid = policy();
        invalid.retention_deadline = invalid.recording_deadline + UPLOAD_GRACE_SECONDS - 1;
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::RetentionBeforeUploadDeadline)
        );

        let mut invalid = policy();
        invalid.recording_deadline = i64::MAX - UPLOAD_GRACE_SECONDS + 1;
        invalid.retention_deadline = i64::MAX;
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::UploadDeadlineOverflow)
        );
    }

    #[test]
    fn validates_required_allowed_and_nonduplicated_scopes() {
        let mut invalid = policy();
        invalid.scopes = vec!["session:create".into(), "session:write".into()];
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::MissingRequiredScope)
        );

        let mut invalid = policy();
        invalid.scopes.push("session:revoke".into());
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::DisallowedScope(
                "session:revoke".into()
            ))
        );

        let mut invalid = policy();
        invalid.scopes.push("session:create".into());
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::DuplicateScope)
        );
    }

    #[test]
    fn emits_valid_process_risk_policy_and_requires_its_scope() {
        let mut trusted = policy();
        trusted.scopes.push("analysis:process-risk".into());
        trusted.process_risk_policy = Some(process_risk_policy());
        let bound = build_participant_entitlement(trusted, 1_800_000_000).unwrap();
        let entitlement = &bound.claim.entitlements[0];
        assert_eq!(entitlement.process_risk_policy, Some(process_risk_policy()));
        let claim = bound.hydra_access_token_claims();
        assert_eq!(
            claim["ext"]["proctoring"]["entitlements"][0]["process_risk_policy"]["version"],
            "host-policy-2026-01"
        );

        let mut missing_scope = policy();
        missing_scope.process_risk_policy = Some(process_risk_policy());
        assert_eq!(
            build_participant_entitlement(missing_scope, 1_800_000_000),
            Err(EntitlementBuildError::ProcessRiskPolicyScopeMismatch)
        );

        let mut missing_policy = policy();
        missing_policy.scopes.push("analysis:process-risk".into());
        assert_eq!(
            build_participant_entitlement(missing_policy, 1_800_000_000),
            Err(EntitlementBuildError::ProcessRiskPolicyScopeMismatch)
        );
    }

    #[test]
    fn emits_host_live_media_policy_and_requires_publish_scope() {
        let mut trusted = policy();
        trusted.scopes.push("live:publish".into());
        trusted.live_media_policy = Some(LiveMediaPolicy {
            required: true,
            version: 2,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::Microphone],
        });
        let claim = build_participant_entitlement(trusted, 1_800_000_000).unwrap();
        let value = claim.hydra_access_token_claims();
        assert_eq!(
            value["ext"]["proctoring"]["entitlements"][0]["live_media_policy"]["required"],
            true
        );
        assert_eq!(
            value["ext"]["proctoring"]["entitlements"][0]["live_media_policy"]["version"],
            2
        );
        assert_eq!(
            value["ext"]["proctoring"]["entitlements"][0]["live_media_policy"]["allowed_sources"],
            json!(["screen_share", "microphone"])
        );

        let mut missing_scope = policy();
        missing_scope.live_media_policy = Some(LiveMediaPolicy {
            required: true,
            ..LiveMediaPolicy::default()
        });
        assert_eq!(
            build_participant_entitlement(missing_scope, 1_800_000_000),
            Err(EntitlementBuildError::LiveMediaPolicyScopeMismatch)
        );
    }

    #[test]
    fn rejects_invalid_host_live_media_policies() {
        let mut invalid = policy();
        invalid.scopes.push("live:publish".into());
        invalid.live_media_policy = Some(LiveMediaPolicy {
            required: false,
            version: 1,
            allowed_sources: vec![
                LiveMediaSource::ScreenShare,
                LiveMediaSource::Microphone,
                LiveMediaSource::Microphone,
            ],
        });
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidLiveMediaPolicy)
        );

        let mut invalid = policy();
        invalid.scopes.push("live:publish".into());
        invalid.live_media_policy = Some(LiveMediaPolicy {
            required: false,
            version: 1,
            allowed_sources: vec![LiveMediaSource::Microphone],
        });
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidLiveMediaPolicy)
        );
    }

    #[test]
    fn rejects_invalid_process_risk_policy_bounds_and_names() {
        let mut invalid = policy();
        invalid.scopes.push("analysis:process-risk".into());
        let mut process_policy = process_risk_policy();
        process_policy.snapshot_interval_secs = 29;
        invalid.process_risk_policy = Some(process_policy);
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidProcessRiskPolicy)
        );

        let mut invalid = policy();
        invalid.scopes.push("analysis:process-risk".into());
        let mut process_policy = process_risk_policy();
        process_policy.rules.push(ProcessRiskRule {
            id: "RULE-1".into(),
            executable_names: vec!["other.exe".into()],
        });
        invalid.process_risk_policy = Some(process_policy);
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidProcessRiskPolicy)
        );

        let mut invalid = policy();
        invalid.scopes.push("analysis:process-risk".into());
        let mut process_policy = process_risk_policy();
        process_policy.rules[0].executable_names[0] = "C:\\private\\tool.exe".into();
        invalid.process_risk_policy = Some(process_policy);
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidProcessRiskPolicy)
        );
    }

    #[test]
    fn rejects_oversized_process_risk_policy() {
        let mut invalid = policy();
        invalid.scopes.push("analysis:process-risk".into());
        let mut process_policy = process_risk_policy();
        process_policy.rules[0].executable_names = (0..18)
            .map(|index| format!("tool-{index}-{}.exe", "x".repeat(108)))
            .collect();
        assert!(
            process_policy.serialized_size_bytes().unwrap() > MAX_PROCESS_RISK_POLICY_JSON_BYTES
        );
        invalid.process_risk_policy = Some(process_policy);
        assert_eq!(
            build_participant_entitlement(invalid, 1_800_000_000),
            Err(EntitlementBuildError::InvalidProcessRiskPolicy)
        );
    }
}
