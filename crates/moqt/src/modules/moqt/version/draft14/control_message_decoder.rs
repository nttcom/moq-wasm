use std::io::Cursor;

use bytes::{Buf, BytesMut};
use tokio_util::codec::Decoder;

use crate::modules::moqt::{
    control_plane::control_messages::{
        control_message_type::ControlMessageType,
        messages::{
            client_setup::ClientSetup, fetch::Fetch, fetch_cancel::FetchCancel, fetch_ok::FetchOk,
            go_away::GoAway, max_request_id::MaxRequestId, namespace_ok::NamespaceOk,
            publish::Publish, publish_done::PublishDone, publish_namespace::PublishNamespace,
            publish_namespace_cancel::PublishNamespaceCancel,
            publish_namespace_done::PublishNamespaceDone, publish_ok::PublishOk,
            request_error::RequestError, requests_blocked::RequestsBlocked,
            server_setup::ServerSetup, subscribe::Subscribe,
            subscribe_namespace::SubscribeNamespace, subscribe_ok::SubscribeOk,
            subscribe_update::SubscribeUpdate, unsubscribe::Unsubscribe,
            unsubscribe_namespace::UnsubscribeNamespace,
        },
    },
    data_plane::stream::stream_receiver::StreamReceiver,
    version::draft14::received_message::ReceivedMessage,
};
use crate::wire::take_control_message;

pub(crate) type BiStreamReceiver = StreamReceiver<1024, ControlMessageDecoder>;

pub(crate) struct ControlMessageDecoder;

impl Decoder for ControlMessageDecoder {
    type Item = ReceivedMessage;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let (message_type, payload) = match take_control_message(src)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
        {
            Some(frame) => frame,
            None => return Ok(None),
        };

        Ok(Some(self.resolve_message(message_type, payload)))
    }
}

impl ControlMessageDecoder {
    fn resolve_message(
        &self,
        message_type: ControlMessageType,
        payload: BytesMut,
    ) -> ReceivedMessage {
        let mut cursor = Cursor::new(payload.as_ref());

        match message_type {
            ControlMessageType::ClientSetup => Self::decode_payload(
                &mut cursor,
                ClientSetup::decode,
                ReceivedMessage::ClientSetup,
            ),
            ControlMessageType::ServerSetup => Self::decode_payload(
                &mut cursor,
                ServerSetup::decode,
                ReceivedMessage::ServerSetup,
            ),
            ControlMessageType::GoAway => {
                Self::decode_payload(&mut cursor, GoAway::decode, ReceivedMessage::GoAway)
            }
            ControlMessageType::MaxRequestId => Self::decode_payload(
                &mut cursor,
                MaxRequestId::decode,
                ReceivedMessage::MaxRequestId,
            ),
            ControlMessageType::RequestsBlocked => Self::decode_payload(
                &mut cursor,
                RequestsBlocked::decode,
                ReceivedMessage::RequestsBlocked,
            ),
            ControlMessageType::Subscribe => {
                Self::decode_payload(&mut cursor, Subscribe::decode, ReceivedMessage::Subscribe)
            }
            ControlMessageType::SubscribeOk => Self::decode_payload(
                &mut cursor,
                SubscribeOk::decode,
                ReceivedMessage::SubscribeOk,
            ),
            ControlMessageType::SubscribeError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::SubscribeError,
            ),
            ControlMessageType::SubscribeUpdate => Self::decode_payload(
                &mut cursor,
                SubscribeUpdate::decode,
                ReceivedMessage::SubscribeUpdate,
            ),
            ControlMessageType::UnSubscribe => Self::decode_payload(
                &mut cursor,
                Unsubscribe::decode,
                ReceivedMessage::Unsubscribe,
            ),
            ControlMessageType::PublishDone => Self::decode_payload(
                &mut cursor,
                PublishDone::decode,
                ReceivedMessage::PublishDone,
            ),
            ControlMessageType::Publish => {
                Self::decode_payload(&mut cursor, Publish::decode, ReceivedMessage::Publish)
            }
            ControlMessageType::PublishOk => {
                Self::decode_payload(&mut cursor, PublishOk::decode, ReceivedMessage::PublishOk)
            }
            ControlMessageType::PublishError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::PublishError,
            ),
            ControlMessageType::Fetch => {
                Self::decode_payload(&mut cursor, Fetch::decode, ReceivedMessage::Fetch)
            }
            ControlMessageType::FetchOk => {
                Self::decode_payload(&mut cursor, FetchOk::decode, ReceivedMessage::FetchOk)
            }
            ControlMessageType::FetchError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::FetchError,
            ),
            ControlMessageType::FetchCancel => Self::decode_payload(
                &mut cursor,
                FetchCancel::decode,
                ReceivedMessage::FetchCancel,
            ),
            ControlMessageType::TrackStatus => {
                Self::decode_payload(&mut cursor, Subscribe::decode, ReceivedMessage::TrackStatus)
            }
            ControlMessageType::TrackStatusOk => Self::decode_payload(
                &mut cursor,
                SubscribeOk::decode,
                ReceivedMessage::TrackStatusOk,
            ),
            ControlMessageType::TrackStatusError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::TrackStatusError,
            ),
            ControlMessageType::PublishNamespace => Self::decode_payload(
                &mut cursor,
                PublishNamespace::decode,
                ReceivedMessage::PublishNamespace,
            ),
            ControlMessageType::PublishNamespaceOk => Self::decode_payload(
                &mut cursor,
                NamespaceOk::decode,
                ReceivedMessage::PublishNamespaceOk,
            ),
            ControlMessageType::PublishNamespaceError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::PublishNamespaceError,
            ),
            ControlMessageType::PublishNamespaceDone => Self::decode_payload(
                &mut cursor,
                PublishNamespaceDone::decode,
                ReceivedMessage::PublishNamespaceDone,
            ),
            ControlMessageType::PublishNamespaceCancel => Self::decode_payload(
                &mut cursor,
                PublishNamespaceCancel::decode,
                ReceivedMessage::PublishNamespaceCancel,
            ),
            ControlMessageType::SubscribeNamespace => Self::decode_payload(
                &mut cursor,
                SubscribeNamespace::decode,
                ReceivedMessage::SubscribeNamespace,
            ),
            ControlMessageType::SubscribeNamespaceOk => Self::decode_payload(
                &mut cursor,
                NamespaceOk::decode,
                ReceivedMessage::SubscribeNamespaceOk,
            ),
            ControlMessageType::SubscribeNamespaceError => Self::decode_payload(
                &mut cursor,
                RequestError::decode,
                ReceivedMessage::SubscribeNamespaceError,
            ),
            ControlMessageType::UnSubscribeNamespace => Self::decode_payload(
                &mut cursor,
                UnsubscribeNamespace::decode,
                ReceivedMessage::UnsubscribeNamespace,
            ),
        }
    }

    fn decode_payload<T>(
        cursor: &mut Cursor<&[u8]>,
        decode: fn(&mut Cursor<&[u8]>) -> anyhow::Result<T>,
        wrap: fn(T) -> ReceivedMessage,
    ) -> ReceivedMessage {
        match decode(cursor) {
            Ok(_) if cursor.has_remaining() => {
                ReceivedMessage::FatalError("control message length does not match".to_string())
            }
            Ok(message) => wrap(message),
            Err(error) => ReceivedMessage::FatalError(format!("{error:#}")),
        }
    }
}
#[cfg(test)]
mod tests {
    use crate::modules::extensions::buf_put_ext::BufPutExt;
    use bytes::{BufMut, BytesMut};
    use tokio_util::codec::Decoder;

    use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
        filter_type::FilterType, group_order::GroupOrder, location::Location,
    };
    use crate::modules::moqt::control_plane::control_messages::messages::{
        fetch_cancel::FetchCancel, go_away::GoAway, max_request_id::MaxRequestId,
        publish_done::PublishDone, publish_namespace_cancel::PublishNamespaceCancel,
        request_error::RequestError, requests_blocked::RequestsBlocked, subscribe::Subscribe,
        subscribe_ok::SubscribeOk, subscribe_update::SubscribeUpdate, unsubscribe::Unsubscribe,
    };
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::content_exists::ContentExists;
    use crate::modules::moqt::version::draft14::received_message::ReceivedMessage;
    use crate::modules::test_support::wire_noise;
    use crate::modules::moqt::control_plane::control_messages::control_message_type::ControlMessageType;
    use crate::wire::encode_control_message;

    use super::ControlMessageDecoder;

    fn frame(message_type: ControlMessageType, payload: BytesMut) -> BytesMut {
        encode_control_message(message_type, payload).unwrap()
    }

    fn make_subscribe() -> Subscribe {
        Subscribe {
            request_id: 7,
            track_namespace: vec!["test".to_string()],
            track_name: "track".to_string(),
            subscriber_priority: 0,
            group_order: GroupOrder::Ascending,
            forward: true,
            filter_type: FilterType::LargestObject,
            authorization_tokens: vec![],
            delivery_timeout: None,
            rendezvous_timeout: None,
            trace_context: None,
            new_group_request: None,
        }
    }

    fn make_subscribe_update() -> SubscribeUpdate {
        SubscribeUpdate {
            request_id: 8,
            subscription_request_id: 7,
            start_location: Location {
                group_id: 10,
                object_id: 0,
            },
            end_group: 20,
            subscriber_priority: 0,
            forward: true,
            authorization_tokens: vec![],
            delivery_timeout: None,
            new_group_request: None,
        }
    }

    #[test]
    fn a_framed_message_of_every_type_decodes_to_a_message_or_a_fatal_error() {
        let message_types =
            (0..=u8::MAX).filter_map(|value| ControlMessageType::try_from(value).ok());
        for message_type in message_types {
            for payload in wire_noise() {
                // Arrange
                let mut frame = frame(message_type, BytesMut::from(&payload[..]));

                // Act
                let decoded = ControlMessageDecoder.decode(&mut frame);

                // Assert: a malformed payload does not wait for more bytes
                assert!(
                    matches!(decoded, Ok(Some(_))) && frame.is_empty(),
                    "{message_type:?} {payload:02x?}: {decoded:?}, {} bytes left",
                    frame.len()
                );
            }
        }
    }

    #[test]
    fn decode_returns_none_for_empty_buffer() {
        let mut decoder = ControlMessageDecoder;
        let mut buf = BytesMut::new();

        let result = decoder.decode(&mut buf).expect("decode should not fail");
        assert!(result.is_none());
    }

    #[test]
    fn decode_waits_for_full_frame_then_completes() {
        let mut decoder = ControlMessageDecoder;
        let subscribe = make_subscribe();
        let framed = frame(ControlMessageType::Subscribe, subscribe.encode().unwrap());

        let mut buf = BytesMut::from(&framed[..framed.len() - 1]);
        let result = decoder.decode(&mut buf).expect("decode should not fail");
        assert!(result.is_none());
        // partial frame must stay in the buffer until the rest arrives
        assert_eq!(buf.len(), framed.len() - 1);

        buf.put_slice(&framed[framed.len() - 1..]);
        let message = decoder
            .decode(&mut buf)
            .expect("decode should not fail")
            .expect("frame should be complete");
        match message {
            ReceivedMessage::Subscribe(decoded) => assert_eq!(decoded, subscribe),
            other => panic!("Expected Subscribe, got {:?}", other),
        }
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_multiple_messages_in_one_buffer() {
        let mut decoder = ControlMessageDecoder;
        let subscribe = make_subscribe();
        let unsubscribe = Unsubscribe { request_id: 7 };

        let mut buf = BytesMut::new();
        buf.unsplit(frame(
            ControlMessageType::Subscribe,
            subscribe.encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::UnSubscribe,
            unsubscribe.encode().unwrap(),
        ));

        let first = decoder
            .decode(&mut buf)
            .expect("decode should not fail")
            .expect("first frame should be complete");
        match first {
            ReceivedMessage::Subscribe(decoded) => assert_eq!(decoded, subscribe),
            other => panic!("Expected Subscribe, got {:?}", other),
        }

        let second = decoder
            .decode(&mut buf)
            .expect("decode should not fail")
            .expect("second frame should be complete");
        match second {
            ReceivedMessage::Unsubscribe(decoded) => assert_eq!(decoded, unsubscribe),
            other => panic!("Expected Unsubscribe, got {:?}", other),
        }
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_rejects_unknown_message_type() {
        let mut decoder = ControlMessageDecoder;
        // 0x3f is not a defined control message type
        let mut buf = BytesMut::new();
        buf.put_u8(0x3f);
        buf.put_u16(0);

        let result = decoder.decode(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn decode_malformed_payload_yields_fatal_error() {
        let mut decoder = ControlMessageDecoder;
        // Subscribe frame whose payload is truncated garbage
        let payload = BytesMut::from(&[0x07_u8][..]);
        let mut buf = frame(ControlMessageType::Subscribe, payload);

        let message = decoder
            .decode(&mut buf)
            .expect("framing should succeed")
            .expect("frame should be complete");
        assert!(matches!(message, ReceivedMessage::FatalError(_)));
    }

    #[test]
    fn decode_payload_longer_than_its_fields_yields_fatal_error() {
        // Arrange
        let mut decoder = ControlMessageDecoder;
        let mut payload = Unsubscribe { request_id: 7 }.encode().unwrap();
        payload.put_u32(0);
        let mut buf = frame(ControlMessageType::UnSubscribe, payload);

        // Act
        let message = decoder
            .decode(&mut buf)
            .expect("framing should succeed")
            .expect("frame should be complete");

        // Assert: draft-14 §9 PROTOCOL_VIOLATION on a Message Length mismatch
        assert!(
            matches!(message, ReceivedMessage::FatalError(_)),
            "{message:?}"
        );
    }

    fn decode_one(message_type: ControlMessageType, payload: BytesMut) -> ReceivedMessage {
        ControlMessageDecoder
            .decode(&mut frame(message_type, payload))
            .expect("framing should succeed")
            .expect("frame should be complete")
    }

    #[test]
    fn decode_reason_phrase_over_1024_bytes_yields_fatal_error() {
        // Arrange: the encoder cuts a reason to 1024 bytes, so write the fields by hand
        let mut payload = BytesMut::new();
        payload.put_varint(7).unwrap();
        payload.put_varint(1).unwrap();
        payload.put_string(&"a".repeat(1025)).unwrap();

        // Act
        let message = decode_one(ControlMessageType::SubscribeError, payload);

        // Assert: draft-14 §1.4.3 PROTOCOL_VIOLATION
        assert!(
            matches!(message, ReceivedMessage::FatalError(_)),
            "{message:?}"
        );
    }

    #[test]
    fn decode_track_namespace_of_0_or_33_fields_yields_fatal_error() {
        // Arrange: the encoder refuses both, so rewrite the count byte of an encoded SUBSCRIBE: cut its field "test" out for 0, add a field "n" to 32 for 33
        let one_field = make_subscribe().encode().unwrap();
        let mut no_fields = BytesMut::from(&one_field[..1]);
        no_fields.put_u8(0);
        no_fields.extend_from_slice(&one_field[7..]);
        let thirty_two_fields = Subscribe {
            track_namespace: vec!["n".to_string(); 32],
            ..make_subscribe()
        }
        .encode()
        .unwrap();
        let mut thirty_three_fields = BytesMut::from(&thirty_two_fields[..1]);
        thirty_three_fields.put_u8(33);
        thirty_three_fields.extend_from_slice(&[1, b'n']);
        thirty_three_fields.extend_from_slice(&thirty_two_fields[2..]);

        for (fields, payload) in [(0, no_fields), (33, thirty_three_fields)] {
            // Act
            let message = decode_one(ControlMessageType::Subscribe, payload);

            // Assert: draft-14 §2.4.1 PROTOCOL_VIOLATION
            assert!(
                matches!(message, ReceivedMessage::FatalError(_)),
                "{fields} fields: {message:?}"
            );
        }
    }

    #[test]
    fn decode_full_track_name_over_4096_bytes_yields_fatal_error() {
        // Arrange: the encoder refuses it, so lengthen the 96-byte track name of an encoded 4,096-byte SUBSCRIBE by one byte
        let at_limit = Subscribe {
            track_namespace: vec!["n".repeat(4000)],
            track_name: "t".repeat(96),
            ..make_subscribe()
        }
        .encode()
        .unwrap();
        // Request ID, field count, 2-byte field length and the field
        let name_offset = 1 + 1 + 2 + 4000;
        let mut over_limit = BytesMut::from(&at_limit[..name_offset]);
        over_limit.put_varint(97).unwrap();
        over_limit.extend_from_slice("t".repeat(97).as_bytes());
        over_limit.extend_from_slice(&at_limit[name_offset + 2 + 96..]);

        // Act
        let message = decode_one(ControlMessageType::Subscribe, over_limit);

        // Assert: draft-14 §2.4.1 PROTOCOL_VIOLATION
        assert!(
            matches!(message, ReceivedMessage::FatalError(_)),
            "{message:?}"
        );
    }

    #[test]
    fn decode_control_messages_added_in_draft14() {
        let mut decoder = ControlMessageDecoder;

        let mut buf = BytesMut::new();
        buf.unsplit(frame(
            ControlMessageType::GoAway,
            GoAway::new("https://relay.example/next".to_string())
                .encode()
                .unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::MaxRequestId,
            MaxRequestId::new(100).encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::RequestsBlocked,
            RequestsBlocked::new(100).encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::SubscribeUpdate,
            make_subscribe_update().encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::PublishDone,
            PublishDone::new(7, 2, 1, "track ended".to_string())
                .encode()
                .unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::FetchCancel,
            FetchCancel::new(3).encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::PublishNamespaceCancel,
            PublishNamespaceCancel::new(vec!["room".to_string()], 1, "expired".to_string())
                .encode()
                .unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::TrackStatus,
            make_subscribe().encode().unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::TrackStatusOk,
            SubscribeOk {
                request_id: 7,
                track_alias: 0,
                expires: 0,
                group_order: GroupOrder::Ascending,
                content_exists: ContentExists::False,
                track_properties: Default::default(),
            }
            .encode()
            .unwrap(),
        ));
        buf.unsplit(frame(
            ControlMessageType::TrackStatusError,
            RequestError {
                request_id: 7,
                error_code: 1,
                reason_phrase: "no such track".to_string(),
            }
            .encode()
            .unwrap(),
        ));

        let decoded: Vec<String> = std::iter::from_fn(|| {
            decoder
                .decode(&mut buf)
                .expect("framing should succeed")
                .map(|message| format!("{:?}", message))
        })
        .collect();

        assert_eq!(
            decoded,
            vec![
                "GoAway",
                "MaxRequestId",
                "RequestsBlocked",
                "SubscribeUpdate",
                "PublishDone",
                "FetchCancel",
                "PublishNamespaceCancel",
                "TrackStatus",
                "TrackStatusOk",
                "TrackStatusError",
            ]
        );
        assert!(buf.is_empty());
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::{super::ControlMessageDecoder, frame};
        use crate::modules::moqt::control_plane::control_messages::control_message_type::ControlMessageType;
        use crate::modules::moqt::version::draft14::received_message::ReceivedMessage;
        use crate::modules::test_support::{control_message_strategies, cuts, decode_in_chunks};

        proptest! {
            #[test]
            fn messages_decode_the_same_however_the_stream_is_split(
                messages in vec(control_message_strategies::subscribe(), 1..4),
                cuts in cuts(),
            ) {
                // Arrange
                let stream: Vec<u8> = messages
                    .iter()
                    .flat_map(|message| frame(ControlMessageType::Subscribe, message.encode().unwrap()))
                    .collect();

                // Act
                let decoded = decode_in_chunks(ControlMessageDecoder, &stream, &cuts);

                // Assert
                let decoded: Vec<_> = decoded
                    .into_iter()
                    .map(|message| match message {
                        ReceivedMessage::Subscribe(subscribe) => subscribe,
                        other => panic!("expected Subscribe, got {other:?}"),
                    })
                    .collect();
                prop_assert_eq!(decoded, messages);
            }
        }
    }
}
