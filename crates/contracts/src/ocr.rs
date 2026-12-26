//! The OCR wire boundary is also used for legacy outbox replay. Never copy
//! unrecognized fields, free-form errors, word boxes or snippets into events.
use serde_json::{Value, json};

pub const EVENT: &str = "analysis.ocr";

/// Normalize old nested results and current summaries to the same representation.
/// This operation must be idempotent across upgrades and lost acknowledgements.
pub fn summary(payload: &Value) -> Value {
    let result = payload.get("result").unwrap_or(payload);
    let count = result
        .get("wordCount")
        .or_else(|| result.get("word_count"))
        .and_then(Value::as_u64)
        .or_else(|| {
            result
                .get("words")?
                .as_array()
                .map(|words| words.len() as u64)
        })
        .unwrap_or_default()
        .min(10_000);
    let status = match result.get("status").and_then(Value::as_str) {
        Some(s @ ("complete" | "partial" | "unavailable" | "failed")) => s,
        _ => "unavailable",
    };
    let mut safe = json!({"wordCount":count,"status":status});
    if let Some(source) = result
        .get("sourceId")
        .or_else(|| result.get("source_id"))
        .and_then(Value::as_str)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:.#".contains(&b))
        })
    {
        safe["sourceId"] = json!(source);
    }
    for (name, parent) in [("timelineOffsetNs", payload), ("capturedAtMs", result)] {
        if let Some(n) = parent.get(name).and_then(Value::as_u64) {
            safe[name] = json!(n);
        }
    }
    if let Some(hash) = result
        .get("modelSha256")
        .or_else(|| result.pointer("/provenance/modelSha256"))
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        safe["modelSha256"] = json!(hash);
    }
    if let Some(ids) = result.get("ruleIds").and_then(Value::as_array) {
        let mut ids: Vec<_> = ids
            .iter()
            .filter_map(Value::as_u64)
            .filter(|id| u32::try_from(*id).is_ok())
            .take(64)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if !ids.is_empty() {
            safe["ruleIds"] = json!(ids);
        }
    }
    safe
}

/// Filter historical copies in the projection feed and audit trail on read.
pub fn filter_envelope(mut envelope: Value) -> Value {
    if envelope.get("kind").and_then(Value::as_str) == Some(EVENT) {
        let mut safe = json!({"kind":EVENT,"payload":summary(&envelope["payload"])});
        for field in ["sequence", "occurred_at_ms"] {
            if let Some(n) = envelope[field].as_i64() {
                safe[field] = json!(n);
            }
        }
        if let Some(id) = envelope["event_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        {
            safe["event_id"] = json!(id);
        }
        envelope = safe;
    }
    envelope
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_and_new_ocr_are_bounded_idempotent_and_safe_for_delivery() {
        let phrase = "Сакрэт".repeat(4096);
        let raw = json!({"timelineOffsetNs":123,"result":{"sourceId":"display:1","words":[{"text":phrase}],"text":phrase,"reason":phrase,"status":"complete","ruleIds":[2,2,3,phrase],"provenance":{"configId":phrase}}});
        let safe = summary(&raw);
        assert_eq!(
            safe,
            json!({"timelineOffsetNs":123,"wordCount":1,"status":"complete","sourceId":"display:1","ruleIds":[2,3]})
        );
        assert_eq!(summary(&safe), safe);
        let envelope = json!({"kind":EVENT,"sequence":10,"payload":raw,"unexpected":phrase});
        let filtered = filter_envelope(envelope);
        assert_eq!(filtered, json!({"kind":EVENT,"sequence":10,"payload":safe}));
        assert_eq!(filter_envelope(filtered.clone()), filtered);
        assert_eq!(
            summary(&Value::Null),
            json!({"wordCount":0,"status":"unavailable"})
        );
        let other = json!({"kind":"capture.started","payload":{"sourceId":"test"}});
        assert_eq!(filter_envelope(other.clone()), other);
    }
}
