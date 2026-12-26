//! Session-scoped consent for additional processing of missed desktop checks.
//! Audio analysis is independent. No other detector may be reconstructed.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryPolicy {
    pub face_presence: bool,
    pub screen_ocr: bool,
}
impl RecoveryPolicy {
    pub fn disabled(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_is_opt_in_and_cannot_authorize_unsupported_detectors() {
        let read = serde_json::from_str::<RecoveryPolicy>;
        assert!(read("{}").unwrap().disabled());
        assert!(!read(r#"{"screen_ocr":true}"#).unwrap().face_presence);
        assert!(!read(r#"{"face_presence":true}"#).unwrap().screen_ocr);
        for invalid in [
            "null",
            r#"{"screen_ocr":1}"#,
            r#"{"gaze":true}"#,
            r#"{"process":true}"#,
            r#"{"face_presence":true,"face_presence":false}"#,
        ] {
            assert!(read(invalid).is_err());
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Detector {
    FacePresence,
    ScreenOcr,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryTask {
    pub version: u8,
    pub id: i64,
    pub detector: Detector,
    pub start_ms: i64,
    pub end_ms: i64,
    pub media: crate::PlaybackItem,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "status", deny_unknown_fields)]
pub enum Observation {
    Face {
        at_ms: i64,
        count: u8,
        model_sha256: String,
    },
    Ocr {
        at_ms: i64,
        word_count: u16,
        rule_ids: Vec<u32>,
        partial: bool,
        model_sha256: String,
    },
    Unavailable {
        reason: UnavailableReason,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    Decoder,
    NoFrame,
    Model,
    Inference,
}

impl Observation {
    pub fn valid_for(&self, detector: Detector, start: i64, end: i64) -> bool {
        let (at, hash) = match self {
            Self::Unavailable { .. } => return true,
            Self::Face {
                at_ms,
                count,
                model_sha256,
            } if detector == Detector::FacePresence && *count <= 32 => (*at_ms, model_sha256),
            Self::Ocr {
                at_ms,
                word_count,
                rule_ids,
                model_sha256,
                ..
            } if detector == Detector::ScreenOcr
                && *word_count <= 10_000
                && rule_ids.len() <= 64
                && rule_ids.windows(2).all(|w| w[0] < w[1]) =>
            {
                (*at_ms, model_sha256)
            }
            _ => return false,
        };
        (start..end).contains(&at)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
    }
}
