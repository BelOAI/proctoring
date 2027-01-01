// Local adaptation of pbjson-types 0.9.0. Keep its JSON spelling and protobuf
// wire representation while using the time crate for UTC dates and offsets.
use crate::Timestamp;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcDateTime, format_description::well_known::Rfc3339};

impl TryFrom<Timestamp> for UtcDateTime {
    type Error = &'static str;

    fn try_from(value: Timestamp) -> Result<Self, Self::Error> {
        // google.protobuf.Timestamp allows years 0001..=9999. Nanoseconds
        // are non-negative even for a timestamp before the Unix epoch.
        if !(-62_135_596_800..=253_402_300_799).contains(&value.seconds) {
            return Err("timestamp seconds outside the protobuf range");
        }
        Self::from_unix_timestamp(value.seconds)
            .and_then(|utc| utc.replace_nanosecond(value.nanos as u32))
            .map_err(|_| "invalid timestamp nanoseconds")
    }
}

impl From<UtcDateTime> for Timestamp {
    fn from(value: UtcDateTime) -> Self {
        Self {
            seconds: value.unix_timestamp(),
            nanos: value.nanosecond() as i32,
        }
    }
}

impl Serialize for Timestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let utc = UtcDateTime::try_from(*self).map_err(serde::ser::Error::custom)?;
        // Preserve the prior +00:00 suffix and 0/3/6/9 fractional digits.
        let fraction = match utc.nanosecond() {
            0 => String::new(),
            n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
            n if n % 1_000 == 0 => format!(".{:06}", n / 1_000),
            n => format!(".{n:09}"),
        };
        serializer.collect_str(&format_args!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}+00:00",
            utc.year(),
            utc.month() as u8,
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second()
        ))
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        let date = OffsetDateTime::parse(&text, &Rfc3339).map_err(serde::de::Error::custom)?;
        let value = Self {
            seconds: date.unix_timestamp(),
            nanos: date.nanosecond() as i32,
        };
        // An offset near either endpoint can move the UTC date out of bounds.
        UtcDateTime::try_from(value).map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}
