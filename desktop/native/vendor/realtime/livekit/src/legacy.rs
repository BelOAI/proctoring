// SPDX-License-Identifier: Apache-2.0
//! Local compatibility adapters for LiveKit 0.12.1. Keep each exception tied to
//! the exact legacy API so rustc reports it when the upstream contract changes.

use crate::{
    DataPacket, DataPacketKind, E2eeOptions, RoomEvent, RoomOptions,
    id::{ParticipantIdentity, ParticipantSid},
};
use livekit_data_stream::backend as ds;
use livekit_protocol as proto;
use livekit_rpc::backend::{RPC_REQUEST_TOPIC, RPC_RESPONSE_TOPIC};

pub(crate) fn take_encryption(options: &mut RoomOptions) -> (Option<E2eeOptions>, bool) {
    // The old option encrypted media only. Only the modern option opts data in.
    let modern = options.encryption.take();
    let encrypt_data = modern.is_some();
    #[expect(
        deprecated,
        reason = "Honor the media-only option for pre-encryption clients"
    )]
    let media_only = options.e2ee.take();
    (modern.or(media_only), encrypt_data)
}

#[expect(
    deprecated,
    reason = "Older SFUs read the inverted DTX flag on AddTrackRequest"
)]
pub(crate) fn set_dtx(request: &mut proto::AddTrackRequest, enabled: bool) {
    request.disable_dtx = !enabled;
}

pub(crate) fn user_packet(packet: DataPacket) -> (proto::DataPacket, DataPacketKind) {
    // The SDK and protobuf enums assign opposite numbers. Never cast between them.
    use proto::data_packet::{Kind, Value};
    let (channel, wire) = if packet.reliable {
        (DataPacketKind::Reliable, Kind::Reliable)
    } else {
        (DataPacketKind::Lossy, Kind::Lossy)
    };
    #[expect(
        deprecated,
        reason = "Older readers use the embedded kind to infer channel reliability"
    )]
    let data = proto::DataPacket {
        kind: wire as i32,
        destination_identities: packet
            .destination_identities
            .into_iter()
            .map(Into::into)
            .collect(),
        value: Some(Value::User(proto::UserPacket {
            payload: packet.payload,
            topic: packet.topic,
            ..Default::default()
        })),
        ..Default::default()
    };
    (data, channel)
}

pub(crate) fn sender(
    sid: Option<ParticipantSid>,
    identity: Option<ParticipantIdentity>,
    user: &mut proto::UserPacket,
) -> (Option<ParticipantSid>, Option<ParticipantIdentity>) {
    // Prefer each envelope field independently for mixed-generation senders.
    #[expect(deprecated, reason = "Old senders put the SID on the nested packet")]
    let sid = sid.or_else(|| std::mem::take(&mut user.participant_sid).try_into().ok());
    #[expect(
        deprecated,
        reason = "Old senders put the identity on the nested packet"
    )]
    let identity = identity.or_else(|| {
        std::mem::take(&mut user.participant_identity)
            .try_into()
            .ok()
    });
    (sid, identity)
}

pub(crate) fn is_simulcasted(info: &proto::TrackInfo) -> bool {
    #[expect(
        deprecated,
        reason = "Old servers may set only the standalone simulcast flag"
    )]
    let flag = info.simulcast;
    #[expect(
        deprecated,
        reason = "Old servers may send layers outside codec metadata"
    )]
    let layers = info.layers.len();
    flag || layers > 1 || info.codecs.iter().any(|codec| codec.layers.len() > 1)
}

// All public readers and raw events must keep internal RPC traffic private.
pub(crate) fn is_internal_topic(topic: &str) -> bool {
    matches!(topic, RPC_REQUEST_TOPIC | RPC_RESPONSE_TOPIC)
}

#[expect(
    deprecated,
    reason = "Raw stream subscribers still require the original header"
)]
pub(crate) fn header(header: &proto::data_stream::Header, sender: &str) -> Option<RoomEvent> {
    (!is_internal_topic(&header.topic)).then(|| RoomEvent::StreamHeaderReceived {
        header: header.clone(),
        participant_identity: sender.to_owned(),
    })
}

#[expect(
    deprecated,
    reason = "Raw stream subscribers still require individual chunks"
)]
pub(crate) fn chunk(
    topic: Option<&str>,
    chunk: ds::Chunk,
    sender: ParticipantIdentity,
) -> Option<RoomEvent> {
    (!topic.is_some_and(is_internal_topic)).then(|| RoomEvent::StreamChunkReceived {
        chunk: chunk.into(),
        participant_identity: sender.into(),
    })
}

#[expect(
    deprecated,
    reason = "Raw stream subscribers still require the original trailer"
)]
pub(crate) fn trailer(
    topic: Option<&str>,
    trailer: ds::Trailer,
    sender: ParticipantIdentity,
) -> Option<RoomEvent> {
    (!topic.is_some_and(is_internal_topic)).then(|| RoomEvent::StreamTrailerReceived {
        trailer: trailer.into(),
        participant_identity: sender.into(),
    })
}
