//! Only closed AAC fragments observed during capture are eligible. Bind the
//! prefix and accepted input watermark to the immutable pending marker. A
//! checksum detects corruption and accidental swaps, not malicious rewriting.
use proctoring_contracts::fmp4::{self, TrackKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AudioCheckpoint {
    bytes: usize,
    accepted_ms: u64,
    checksum: String,
}

impl AudioCheckpoint {
    pub(crate) fn observe(path: &Path, binding: impl Serialize, accepted_ms: u64) -> Option<Self> {
        // An unreadable or not-yet-flushed encoder must not interrupt capture
        // or invalidate an earlier durable checkpoint.
        let mut media = Vec::new();
        File::open(path)
            .ok()?
            .take(fmp4::MAX_OBJECT_BYTES as u64 + 1)
            .read_to_end(&mut media)
            .ok()?;
        let bytes = fmp4::recoverable_prefix(&media, TrackKind::Audio).ok()?;
        let prefix = media.get(..bytes)?;
        Self::duration_ms(prefix, accepted_ms)?;
        Some(Self {
            bytes,
            accepted_ms,
            checksum: Self::checksum(prefix, binding, accepted_ms)?,
        })
    }

    fn checksum(prefix: &[u8], binding: impl Serialize, accepted_ms: u64) -> Option<String> {
        let mut hash = Sha256::new();
        hash.update(b"proctoring-aac-checkpoint-v1");
        hash.update(serde_json::to_vec(&(binding, accepted_ms, prefix.len())).ok()?);
        hash.update(prefix);
        Some(hex::encode(hash.finalize()))
    }

    fn duration_ms(prefix: &[u8], accepted_ms: u64) -> Option<u64> {
        let span = fmp4::inspect(prefix, TrackKind::Audio).ok()?.duration;
        if accepted_ms == 0
            || accepted_ms > fmp4::MAX_OBJECT_DURATION_MS as u64
            || span.exceeds_milliseconds_with_aac_codec_padding(accepted_ms)
        {
            return None;
        }
        // Subtract both maximum AAC-LC padding units before flooring to
        // milliseconds. A buffered resampler cannot advance coverage past
        // the last validated sample or the last accepted input.
        let rate = u128::from(span.aac_sample_rate?);
        let scale = u128::from(span.timescale);
        let ticks = (u128::from(span.ticks) * rate).checked_sub(2048 * scale)?;
        let ms = u64::try_from(ticks * 1000 / (rate * scale)).ok()?;
        (ms > 0 && ms <= accepted_ms).then_some(ms)
    }

    pub(crate) fn recover(&self, media: &[u8], binding: impl Serialize) -> Option<(usize, u64)> {
        let prefix = media.get(..self.bytes)?;
        if self.checksum != Self::checksum(prefix, binding, self.accepted_ms)? {
            return None;
        }
        Some((self.bytes, Self::duration_ms(prefix, self.accepted_ms)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const AUDIO: &[u8] = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-audio.mp4");
    const BINDING: (&str, &str, &str, u64, i64, i64) = ("session", "mic", "object", 7, 100, 99999);

    #[test]
    fn durable_checkpoint_ignores_torn_tail_and_rejects_swapped_or_corrupt_inputs() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::write(&path, AUDIO).unwrap();
        let mark = AudioCheckpoint::observe(&path, BINDING, 1000).unwrap();
        assert!(AudioCheckpoint::observe(&path, BINDING, 1).is_none());
        std::fs::remove_file(path).unwrap();
        let mut mark: AudioCheckpoint =
            serde_json::from_slice(&serde_json::to_vec(&mark).unwrap()).unwrap();
        let (len, ms) = mark.recover(AUDIO, BINDING).unwrap();
        assert_eq!(ms, 978);
        let mut damaged = AUDIO[..len].to_vec();
        damaged.extend_from_slice(b"\0\0\0\x20moof");
        assert_eq!(mark.recover(&damaged, BINDING), Some((len, ms)));
        assert!(mark.recover(&AUDIO[..len - 1], BINDING).is_none());
        damaged[len - 1] ^= 1;
        assert!(mark.recover(&damaged, BINDING).is_none());
        for binding in [
            ("other", "mic", "object", 7, 100, 99999),
            ("session", "other", "object", 7, 100, 99999),
            ("session", "mic", "other", 7, 100, 99999),
            ("session", "mic", "object", 8, 100, 99999),
            ("session", "mic", "object", 7, 101, 99999),
            ("session", "mic", "object", 7, 100, 99998),
        ] {
            assert!(mark.recover(AUDIO, binding).is_none());
        }
        mark.accepted_ms += 1;
        assert!(mark.recover(AUDIO, BINDING).is_none());
    }
}
