// The fixture was generated with the previous registry releases, independently
// of this implementation. Keep the exact wire bytes, including zero elision.
use livekit_common::{EncryptionType, ParticipantIdentity};
use livekit_data_stream::{
    api::{AnyStreamReader, StreamReader},
    backend::{
        Packet,
        incoming::{InputEvent, Manager, OutputEvent, PacketReceived},
        now_millis,
    },
};
use livekit_protocol::data_stream::{Header, header::ContentHeader};
use pbjson_types::Timestamp;
use prost::Message;
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Deserialize)]
struct Legacy {
    minimum_ms: i64,
    maximum_ms: i64,
    timestamps: Vec<WireTime>,
}

#[derive(Deserialize)]
struct WireTime {
    input: String,
    json: String,
    seconds: i64,
    nanos: i32,
    protobuf: Vec<u8>,
}

fn legacy() -> Legacy {
    serde_json::from_str(include_str!("legacy-timestamps.json")).unwrap()
}

#[test]
fn previous_json_offsets_precision_and_protobuf_bytes_are_preserved() {
    let cases = legacy().timestamps;
    assert_eq!(cases.len(), 12);
    for case in cases {
        let value: Timestamp = serde_json::from_value(case.input.into()).unwrap();
        assert_eq!((value.seconds, value.nanos), (case.seconds, case.nanos));
        assert_eq!(serde_json::to_string(&value).unwrap(), case.json);
        assert_eq!(value.encode_to_vec(), case.protobuf);
        assert_eq!(Timestamp::decode(case.protobuf.as_slice()).unwrap(), value);
        assert_eq!(
            serde_json::from_str::<Timestamp>(&case.json).unwrap(),
            value
        );
    }
}

#[test]
fn invalid_protobuf_timestamps_cannot_wrap_or_normalize_into_valid_dates() {
    for (seconds, nanos) in [
        (0, -1),
        (59, 1_000_000_000),
        (0, i32::MIN),
        (-62_135_596_801, 0),
        (253_402_300_800, 0),
        (i64::MAX, 0),
        (i64::MIN, 0),
    ] {
        assert!(serde_json::to_string(&Timestamp { seconds, nanos }).is_err());
    }
    for input in [
        "invalid",
        "2025-02-29T00:00:00Z",
        "1970-01-01T00:00:00",
        "0001-01-01T00:00:00+01:00",
        "9999-12-31T23:59:59-01:00",
    ] {
        assert!(
            serde_json::from_value::<Timestamp>(input.into()).is_err(),
            "{input}"
        );
    }
}

fn wall_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn livekit_byte_and_text_readers_keep_signed_millis_and_out_of_range_fallback() {
    let legacy = legacy();
    let before = wall_millis();
    let sent = now_millis();
    assert!((before..=wall_millis()).contains(&sent));
    for text in [false, true] {
        for timestamp in [
            legacy.minimum_ms,
            -1001,
            -1,
            0,
            1,
            1_789_000_000_123,
            legacy.maximum_ms,
            legacy.minimum_ms - 1,
            legacy.maximum_ms + 1,
            i64::MIN,
            i64::MAX,
        ] {
            let (manager, input, mut output) = Manager::new(None);
            let task = tokio::spawn(manager.run());
            let header = Header {
                stream_id: "compat".into(),
                timestamp,
                content_header: Some(if text {
                    ContentHeader::TextHeader(Default::default())
                } else {
                    ContentHeader::ByteHeader(Default::default())
                }),
                ..Default::default()
            };
            let packet = Packet::Header {
                header: header.into(),
                encryption_type: EncryptionType::None,
            };
            let before = wall_millis();
            input
                .send(InputEvent::PacketReceived(PacketReceived::new(
                    packet,
                    ParticipantIdentity::from("fixture"),
                )))
                .unwrap();
            let Some(OutputEvent::StreamOpened(event)) =
                tokio::time::timeout(Duration::from_secs(5), output.recv())
                    .await
                    .unwrap()
            else {
                panic!("missing stream reader");
            };
            let instant = match event.stream_reader {
                AnyStreamReader::Text(reader) if text => reader.info().timestamp,
                AnyStreamReader::Byte(reader) if !text => reader.info().timestamp,
                _ => panic!("incorrect stream type"),
            };
            let nanos = instant.unix_timestamp_nanos();
            if (legacy.minimum_ms..=legacy.maximum_ms).contains(&timestamp) {
                assert_eq!(nanos, i128::from(timestamp) * 1_000_000);
            } else {
                assert!((before..=wall_millis()).contains(&((nanos / 1_000_000) as i64)));
            }
            input.send(InputEvent::Shutdown).unwrap();
            task.await.unwrap();
        }
    }
}
