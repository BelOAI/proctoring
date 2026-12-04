use proctoring_client_core::FailureReason;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(crate) struct ParticipantError {
    #[serde(flatten)]
    pub reason: FailureReason,
    pub detail: String,
}

impl ParticipantError {
    pub fn new(reason: FailureReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

impl From<String> for ParticipantError {
    fn from(detail: String) -> Self {
        Self::new(FailureReason::OperationFailed, detail)
    }
}

impl From<&str> for ParticipantError {
    fn from(detail: &str) -> Self {
        detail.to_owned().into()
    }
}
