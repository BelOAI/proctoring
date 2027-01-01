// Compile the actual private adapter with the same public SDK and wire types.
#![deny(unfulfilled_lint_expectations)]

#[path = "../../../desktop/native/vendor/realtime/livekit/src/legacy.rs"]
mod legacy;

use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};
use livekit::{DataPacket, DataPacketKind, E2eeOptions, RoomEvent, RoomOptions, id};
use livekit_common::EncryptionType;
use livekit_protocol as proto;
use livekit_rpc::backend::{RPC_REQUEST_TOPIC, RPC_RESPONSE_TOPIC};
use prost::Message;

#[test]
#[expect(deprecated, reason = "Read the legacy DTX field from the wire")]
fn dtx_polarity() {
    for enabled in [false, true] {
        let mut request = proto::AddTrackRequest::default();
        legacy::set_dtx(&mut request, enabled);
        let wire = request.encode_to_vec();
        let decoded = proto::AddTrackRequest::decode(wire.as_slice()).unwrap();
        assert_eq!(decoded.disable_dtx, !enabled);
    }
}

#[test]
#[expect(deprecated, reason = "Check the compatibility reliability field")]
fn channel_matches_wire_reliability() {
    for (reliable, expected, number) in [
        (true, DataPacketKind::Reliable, 0),
        (false, DataPacketKind::Lossy, 1),
    ] {
        let (packet, channel) = legacy::user_packet(DataPacket {
            reliable,
            topic: Some("chat".into()),
            payload: b"hello".to_vec(),
            destination_identities: vec!["student".to_owned().into()],
        });
        let bytes = packet.encode_to_vec();
        let decoded = proto::DataPacket::decode(bytes.as_slice()).unwrap();
        assert_eq!(channel, expected);
        assert_eq!(decoded.kind, number);
        assert_eq!(decoded.destination_identities, ["student"]);
        let Some(proto::data_packet::Value::User(user)) = decoded.value else {
            panic!("expected user data");
        };
        assert_eq!(user.payload, b"hello");
        assert_eq!(user.topic.as_deref(), Some("chat"));
    }
}

#[test]
#[expect(deprecated, reason = "Construct pre-envelope packets")]
fn envelope_fields_take_precedence_independently() {
    for (root_sid, root_identity) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut user = proto::UserPacket {
            participant_sid: "PA_old".into(),
            participant_identity: "old".into(),
            ..Default::default()
        };
        let (sid, identity) = legacy::sender(
            root_sid.then(|| "PA_new".to_owned().try_into().unwrap()),
            root_identity.then(|| "new".to_owned().into()),
            &mut user,
        );
        assert_eq!(
            sid.unwrap().as_str(),
            if root_sid { "PA_new" } else { "PA_old" }
        );
        assert_eq!(
            identity.unwrap().as_str(),
            if root_identity { "new" } else { "old" }
        );
    }
}

#[test]
#[expect(
    deprecated,
    reason = "Exercise both historical simulcast representations"
)]
fn either_simulcast_representation_is_enough() {
    let mut info = proto::TrackInfo::default();
    assert!(!legacy::is_simulcasted(&info));
    info.simulcast = true;
    assert!(legacy::is_simulcasted(&info));
    info.simulcast = false;
    info.layers = vec![Default::default(); 2];
    assert!(legacy::is_simulcasted(&info));
    info.layers.clear();
    info.codecs.push(Default::default());
    info.codecs[0].layers.push(Default::default());
    assert!(!legacy::is_simulcasted(&info));
    info.codecs[0].layers.push(Default::default());
    assert!(legacy::is_simulcasted(&info));
}

#[test]
#[expect(deprecated, reason = "Check the old media-only option")]
fn only_modern_configuration_enables_data_encryption() {
    let mut options = RoomOptions::default();
    let config = |size| E2eeOptions {
        encryption_type: EncryptionType::None,
        key_provider: KeyProvider::new(KeyProviderOptions {
            key_ring_size: size,
            ..Default::default()
        }),
    };
    assert!(options.e2ee.is_none() && options.encryption.is_none());
    options.e2ee = Some(config(2));
    let (selected, data) = legacy::take_encryption(&mut options);
    assert_eq!(selected.unwrap().key_provider.key_ring_size(), 2);
    assert!(!data);
    options.e2ee = Some(config(2));
    options.encryption = Some(config(4));
    let (selected, data) = legacy::take_encryption(&mut options);
    assert_eq!(selected.unwrap().key_provider.key_ring_size(), 4);
    assert!(data);
    assert!(options.e2ee.is_none() && options.encryption.is_none());
}

#[test]
fn raw_stream_events_exclude_internal_rpc_topics() {
    for (topic, public) in [
        (RPC_REQUEST_TOPIC, false),
        (RPC_RESPONSE_TOPIC, false),
        ("chat", true),
    ] {
        let header = proto::data_stream::Header {
            topic: topic.into(),
            ..Default::default()
        };
        let sender = || "teacher".to_owned().into();
        assert_eq!(legacy::header(&header, "teacher").is_some(), public);
        assert_eq!(
            legacy::chunk(Some(topic), Default::default(), sender()).is_some(),
            public
        );
        assert_eq!(
            legacy::trailer(Some(topic), Default::default(), sender()).is_some(),
            public
        );
    }
}
