//! Versioned wire types shared by the server and client toolkit.
mod device_policy;
pub mod fmp4;
pub use device_policy::DevicePolicy;
pub mod ocr;
pub mod recovery;
pub use recovery::RecoveryPolicy;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const API_VERSION: u32 = 1;
/// Participant admission support for mandatory live viewing.
pub const LIVE_POLICY_SUPPORT_HEADER: &str = "x-proctoring-live-policy";
pub const LIVE_POLICY_SUPPORT_VERSION: &str = "1";

/// Decode an OIDC epoch-second claim. Some providers re-encode whole seconds
/// in exponent form when they copy custom consent claims into a signed JWT.
pub fn oidc_epoch_seconds(value: &serde_json::Value) -> Option<i64> {
    if let Some(seconds) = value.as_i64() {
        return Some(seconds);
    }
    const MAX_SAFE_FLOAT_INTEGER: f64 = 9_007_199_254_740_991.0;
    let seconds = value.as_f64()?;
    (seconds.abs() <= MAX_SAFE_FLOAT_INTEGER && seconds.fract() == 0.0).then_some(seconds as i64)
}

pub fn deserialize_oidc_epoch_seconds<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    oidc_epoch_seconds(&value)
        .ok_or_else(|| serde::de::Error::custom("expected a whole number of epoch seconds"))
}

#[cfg(test)]
#[test]
fn oidc_accepts_hydra_whole_seconds_in_exponent_form() {
    let parse = |value| oidc_epoch_seconds(&serde_json::from_str(value).unwrap());
    assert_eq!(parse("1.796392263e+09"), Some(1_796_392_263));
    assert_eq!(parse("1796392263"), Some(1_796_392_263));
    assert_eq!(parse("1.7963922635e+09"), None);
    assert_eq!(parse("9.007199254740992e+15"), None);
    assert_eq!(parse("\"1796392263\""), None);
}

fn is_false(value: &bool) -> bool {
    !*value
}
/// Compact JSON bound for host process-risk policy so the admitted client can
/// cache it in platform credential stores, including Windows Credential Manager.
pub const MAX_PROCESS_RISK_POLICY_JSON_BYTES: usize = 2_048;

/// A live publisher source that may be enabled for an admitted session.
///
/// This is deliberately separate from recording capture policy: a recording
/// may capture evidence locally without granting permission to publish it to
/// a live reviewer.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LiveMediaSource {
    ScreenShare,
    Microphone,
    Camera,
    SystemAudio,
}

impl LiveMediaSource {
    /// LiveKit source names used by `video.canPublishSources`.
    pub const fn livekit_name(self) -> &'static str {
        match self {
            Self::ScreenShare => "screen_share",
            Self::Microphone => "microphone",
            Self::Camera => "camera",
            Self::SystemAudio => "screen_share_audio",
        }
    }
}

/// Immutable host-issued source allowlist copied into the admitted session.
/// Default admission allows all supported categories, subject to the active
/// viewer lease and any required participant consent.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveMediaPolicy {
    pub version: u32,
    /// The participant must leave live viewing enabled during this session.
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    pub allowed_sources: Vec<LiveMediaSource>,
}

impl Default for LiveMediaPolicy {
    fn default() -> Self {
        Self {
            version: 1,
            required: false,
            allowed_sources: vec![
                LiveMediaSource::ScreenShare,
                LiveMediaSource::Camera,
                LiveMediaSource::Microphone,
                LiveMediaSource::SystemAudio,
            ],
        }
    }
}

/// Per-session affirmative participant consent. It is bound to the session,
/// policy version, and selected source so stale consent cannot be replayed.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveMediaConsent {
    pub session_id: Uuid,
    pub policy_version: u32,
    pub source: LiveMediaSource,
    pub accepted_at_ms: i64,
}

/// Whether a requested source can be published under both host policy and
/// current-session participant consent.
pub fn live_source_is_authorized(
    policy: &LiveMediaPolicy,
    consent: Option<&LiveMediaConsent>,
    session_id: Uuid,
    source: LiveMediaSource,
) -> bool {
    policy.allowed_sources.contains(&source)
        && consent.is_some_and(|consent| {
            consent.session_id == session_id
                && consent.policy_version == policy.version
                && consent.source == source
                && consent.accepted_at_ms > 0
        })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    /// An entitlement reference from the host token. Never treated as authority by itself.
    pub entitlement_id: String,
    /// Stable across retries of the same admission command.
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeRequest {
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdmissionResponse {
    pub session_id: Uuid,
    pub credential: String,
    pub recording_deadline: i64,
    pub upload_deadline: i64,
    pub capture_policy_version: u32,
    /// Immutable host policy copied from the validated entitlement at admission.
    pub process_risk_policy: Option<ProcessRiskPolicySpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Admitted,
    Recording,
    Uploading,
    Completed,
    Revoked,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionSnapshot {
    pub session_id: Uuid,
    pub status: SessionStatus,
    pub revision: i64,
    pub capture_status: String,
    pub storage_status: String,
    pub media_validation_status: String,
    pub review_status: String,
}

/// Capture policy and operations fixed by the signed entitlement at admission.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCapabilities {
    pub session_id: Uuid,
    pub allowed_operations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_profile: Option<String>,
    pub capture_policy_version: u32,
    pub recording_deadline: i64,
    pub upload_deadline: i64,
    pub retention_deadline: i64,
    /// Host-issued exact-basename process policy, when authorized for the
    /// admitted session. This is never inferred by the client.
    pub process_risk_policy: Option<ProcessRiskPolicySpec>,
    /// Host-issued requirements and allowlist for live publication.
    pub live_media_policy: LiveMediaPolicy,
    #[serde(default, skip_serializing_if = "DevicePolicy::is_default")]
    pub device_policy: DevicePolicy,
    #[serde(default, skip_serializing_if = "RecoveryPolicy::disabled")]
    pub recovery_policy: RecoveryPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveMediaConsentRequest {
    pub source: LiveMediaSource,
    pub policy_version: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveMediaConsentReceipt {
    pub session_id: Uuid,
    pub source: LiveMediaSource,
    pub policy_version: u32,
    pub accepted_at_ms: i64,
}

/// Host-owned process policy delivered to the admitted participant client.
/// Names are executable basenames, not paths, command lines, or globs.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRiskPolicySpec {
    pub version: String,
    /// Host-selected cadence in seconds, bounded by the server to 30..=3600.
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventBatch {
    pub events: Vec<SessionEvent>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEvent {
    pub sequence: i64,
    pub kind: String,
    pub occurred_at_ms: i64,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EventAck {
    pub acknowledged_sequence: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChangeEvent {
    pub cursor: i64,
    pub session_id: Uuid,
    pub revision: i64,
    pub event_type: String,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChangePage {
    pub collection_id: Uuid,
    pub items: Vec<ChangeEvent>,
    pub next_cursor: i64,
}

/// A finalized media or evidence segment that the client is ready to upload.
/// Digests are lower-case hexadecimal SHA-256 and standard Base64 MD5.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRegistration {
    pub object_id: Uuid,
    pub source_id: String,
    pub segment_index: u64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub size_bytes: u64,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_profile: Option<String>,
    pub sha256: String,
    pub content_md5: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceCompletionRequest {
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Captured,
    Pending,
    Gap,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CoverageRange {
    pub source_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub state: CoverageState,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionManifestRequest {
    pub manifest_id: Uuid,
    pub expected_object_ids: Vec<Uuid>,
    pub coverage: Vec<CoverageRange>,
    pub final_event_sequence: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionManifestReceipt {
    pub manifest_id: Uuid,
    pub object_count: u32,
    pub manifest_sha256: String,
    pub capture_status: String,
    pub storage_status: String,
    pub media_validation_status: String,
    pub review_status: String,
    pub completed_at: i64,
}

/// Human-authored review annotation. Automated findings use a separate model.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewAnnotationCreate {
    /// Client-generated UUID reused for retries of this create command.
    pub annotation_id: Uuid,
    pub at_ms: i64,
    /// Optional inclusive end of the highlighted interval. Omitted for a point note.
    pub ended_at_ms: Option<i64>,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewAnnotation {
    pub annotation_id: Uuid,
    pub session_id: Uuid,
    pub sequence: i64,
    pub at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub text: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewAnnotationPage {
    pub items: Vec<ReviewAnnotation>,
    pub next_sequence: Option<i64>,
}

/// Provenance for an automated analysis component. Model fields may be absent
/// for deterministic or non-model detectors, but component identity is always
/// required so reviewers can distinguish outputs from different releases.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AnalysisProvenance {
    pub component_id: String,
    pub component_version: String,
    pub model_id: Option<String>,
    pub model_version: Option<String>,
    pub model_sha256: Option<String>,
    pub config_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStatus {
    Complete,
    Partial,
    Unavailable,
    Failed,
}

/// Automated transcript segment. Human-authored notes remain
/// `ReviewAnnotation` and are stored separately.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSegmentCreate {
    pub transcript_id: Uuid,
    pub source_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub text: String,
    pub language: Option<String>,
    pub status: TranscriptStatus,
    pub provenance: AnalysisProvenance,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TranscriptSegment {
    pub transcript_id: Uuid,
    pub session_id: Uuid,
    pub sequence: i64,
    pub source_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub text: String,
    pub language: Option<String>,
    pub status: TranscriptStatus,
    pub provenance: AnalysisProvenance,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TranscriptPage {
    pub items: Vec<TranscriptSegment>,
    pub next_sequence: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FindingStatus {
    Detected,
    NotDetected,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

/// Machine-generated detector result. It is never a human adjudication.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutomatedFindingCreate {
    pub finding_id: Uuid,
    pub source_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub finding_type: Option<String>,
    pub severity: Option<FindingSeverity>,
    pub summary: String,
    pub details: serde_json::Value,
    pub status: FindingStatus,
    pub provenance: AnalysisProvenance,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AutomatedFinding {
    pub finding_id: Uuid,
    pub session_id: Uuid,
    pub sequence: i64,
    pub source_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub finding_type: Option<String>,
    pub severity: Option<FindingSeverity>,
    pub summary: String,
    pub details: serde_json::Value,
    pub status: FindingStatus,
    pub provenance: AnalysisProvenance,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AutomatedFindingPage {
    pub items: Vec<AutomatedFinding>,
    pub next_sequence: Option<i64>,
}

/// Allowlisted, privacy-filtered capture and analysis telemetry for reviewers.
/// This is technical evidence and is never a human annotation or conclusion.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewTechnicalEvent {
    pub sequence: i64,
    pub kind: String,
    pub occurred_at_ms: i64,
    pub source_id: Option<String>,
    pub state: Option<String>,
    pub summary: String,
    pub details: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewTechnicalEventPage {
    pub items: Vec<ReviewTechnicalEvent>,
    pub next_sequence: Option<i64>,
}

/// Short-lived, per-object access for reviewer playback. Object keys and
/// storage credentials never leave the service.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlaybackItem {
    pub object_id: Uuid,
    pub source_id: String,
    pub segment_index: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub size_bytes: i64,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_profile: Option<String>,
    pub sha256: String,
    pub integrity_verification: EvidenceIntegrityVerification,
    pub media_validation_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlaybackPage {
    pub items: Vec<PlaybackItem>,
    pub next_object_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CoveragePage {
    pub items: Vec<CoverageRange>,
    pub next_index: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RetentionStatus {
    pub session_id: Uuid,
    pub retention_deadline: i64,
    pub retained_deleted_at: Option<i64>,
    pub objects_remaining: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuditEvent {
    pub cursor: i64,
    pub session_id: Uuid,
    pub actor_subject: String,
    pub action: String,
    pub details: serde_json::Value,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuditPage {
    pub items: Vec<AuditEvent>,
    pub next_cursor: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceState {
    Uploading,
    Verified,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityVerificationStatus {
    ProviderVerified,
    ClientDeclared,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageChecksumMethod {
    ProviderSha256FullObject,
    MultipartEtagPartMd5,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StorageChecksumVerification {
    pub method: StorageChecksumMethod,
    /// For provider SHA-256 this is lower-case hex; for multipart it is the
    /// exact unquoted provider ETag (a composite of the confirmed part MD5s).
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EvidenceIntegrityVerification {
    /// The object store confirmed the persisted object length.
    pub object_size: IntegrityVerificationStatus,
    /// Identifies precisely which stored-byte checksum the provider confirmed.
    pub storage_checksum: StorageChecksumVerification,
    /// Whether `EvidenceReceipt.sha256` was verified as the entire stored
    /// object or is still the client's declared whole-object digest.
    pub whole_object_sha256: IntegrityVerificationStatus,
}

impl EvidenceIntegrityVerification {
    pub fn direct_provider_sha256(sha256_hex: impl Into<String>) -> Self {
        Self {
            object_size: IntegrityVerificationStatus::ProviderVerified,
            storage_checksum: StorageChecksumVerification {
                method: StorageChecksumMethod::ProviderSha256FullObject,
                value: sha256_hex.into(),
            },
            whole_object_sha256: IntegrityVerificationStatus::ProviderVerified,
        }
    }

    pub fn multipart_part_md5_etag(etag: impl Into<String>) -> Self {
        Self {
            object_size: IntegrityVerificationStatus::ProviderVerified,
            storage_checksum: StorageChecksumVerification {
                method: StorageChecksumMethod::MultipartEtagPartMd5,
                value: etag.into(),
            },
            whole_object_sha256: IntegrityVerificationStatus::ClientDeclared,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EvidenceUpload {
    pub object_id: Uuid,
    pub state: EvidenceState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity_verification: Option<EvidenceIntegrityVerification>,
    /// Omitted for verified objects. The URL is short lived and scoped to one object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub required_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EvidenceReceipt {
    pub object_id: Uuid,
    pub state: EvidenceState,
    pub size_bytes: u64,
    pub sha256: String,
    pub integrity_verification: EvidenceIntegrityVerification,
    pub verified_at: Option<i64>,
    pub media_validation_status: String,
    pub review_status: String,
}

#[cfg(test)]
mod evidence_integrity_tests {
    use super::EvidenceIntegrityVerification;

    #[test]
    fn direct_receipt_marks_full_object_sha256_as_provider_verified() {
        let value = serde_json::to_value(EvidenceIntegrityVerification::direct_provider_sha256(
            "ab".repeat(32),
        ))
        .unwrap();
        assert_eq!(value["object_size"], "provider_verified");
        assert_eq!(
            value["storage_checksum"]["method"],
            "provider_sha256_full_object"
        );
        assert_eq!(value["storage_checksum"]["value"], "ab".repeat(32));
        assert_eq!(value["whole_object_sha256"], "provider_verified");
    }

    #[test]
    fn multipart_receipt_does_not_claim_the_whole_sha256_was_verified() {
        let value = serde_json::to_value(EvidenceIntegrityVerification::multipart_part_md5_etag(
            "1a2b-2",
        ))
        .unwrap();
        assert_eq!(value["object_size"], "provider_verified");
        assert_eq!(
            value["storage_checksum"]["method"],
            "multipart_etag_part_md5"
        );
        assert_eq!(value["storage_checksum"]["value"], "1a2b-2");
        assert_eq!(value["whole_object_sha256"], "client_declared");
    }
}

#[cfg(test)]
mod live_media_policy_tests {
    use super::*;

    #[test]
    fn persisted_legacy_policy_defaults_to_optional() {
        let legacy = serde_json::json!({"version": 1, "allowed_sources": ["screen_share"]});
        let mut policy: LiveMediaPolicy = serde_json::from_value(legacy.clone()).unwrap();
        assert!(!policy.required);
        assert_eq!(serde_json::to_value(&policy).unwrap(), legacy);
        policy.required = true;
        let mandatory = serde_json::to_value(&policy).unwrap();
        assert_eq!(mandatory["required"], true);
        assert!(
            serde_json::from_value::<LiveMediaPolicy>(mandatory)
                .unwrap()
                .required
        );
    }

    #[test]
    fn microphone_requires_session_bound_consent_and_host_allowlist() {
        let session_id = Uuid::new_v4();
        let policy = LiveMediaPolicy {
            required: false,
            version: 3,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::Microphone],
        };
        let consent = LiveMediaConsent {
            session_id,
            policy_version: 3,
            source: LiveMediaSource::Microphone,
            accepted_at_ms: 1_700_000_000_000,
        };

        assert!(!live_source_is_authorized(
            &policy,
            None,
            session_id,
            LiveMediaSource::Microphone
        ));
        assert!(!live_source_is_authorized(
            &policy,
            Some(&consent),
            Uuid::new_v4(),
            LiveMediaSource::Microphone
        ));
        assert!(live_source_is_authorized(
            &policy,
            Some(&consent),
            session_id,
            LiveMediaSource::Microphone
        ));

        let screen_only = LiveMediaPolicy {
            required: false,
            version: 1,
            allowed_sources: vec![LiveMediaSource::ScreenShare],
        };
        assert!(!live_source_is_authorized(
            &screen_only,
            Some(&consent),
            session_id,
            LiveMediaSource::Microphone
        ));
    }

    #[test]
    fn system_audio_uses_screen_share_audio_and_requires_exact_consent() {
        let session_id = Uuid::new_v4();
        let policy = LiveMediaPolicy {
            required: false,
            version: 9,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::SystemAudio],
        };
        let consent = LiveMediaConsent {
            session_id,
            policy_version: 9,
            source: LiveMediaSource::SystemAudio,
            accepted_at_ms: 1_700_000_000_000,
        };

        assert_eq!(
            LiveMediaSource::SystemAudio.livekit_name(),
            "screen_share_audio"
        );
        assert!(!live_source_is_authorized(
            &policy,
            None,
            session_id,
            LiveMediaSource::SystemAudio
        ));
        assert!(!live_source_is_authorized(
            &policy,
            Some(&consent),
            session_id,
            LiveMediaSource::Microphone
        ));
        let mut stale_consent = consent.clone();
        stale_consent.policy_version -= 1;
        assert!(!live_source_is_authorized(
            &policy,
            Some(&stale_consent),
            session_id,
            LiveMediaSource::SystemAudio
        ));
        assert!(live_source_is_authorized(
            &policy,
            Some(&consent),
            session_id,
            LiveMediaSource::SystemAudio
        ));
    }

    #[test]
    fn policy_defaults_to_all_supported_sources_and_serializes_canonical_livekit_names() {
        assert_eq!(
            LiveMediaPolicy::default().allowed_sources,
            vec![
                LiveMediaSource::ScreenShare,
                LiveMediaSource::Camera,
                LiveMediaSource::Microphone,
                LiveMediaSource::SystemAudio
            ]
        );
        assert_eq!(LiveMediaSource::Microphone.livekit_name(), "microphone");
        assert_eq!(LiveMediaSource::Camera.livekit_name(), "camera");
        assert_eq!(
            LiveMediaSource::SystemAudio.livekit_name(),
            "screen_share_audio"
        );
        assert_eq!(
            serde_json::to_value(LiveMediaSource::ScreenShare).unwrap(),
            serde_json::json!("screen_share")
        );
    }
}
