use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use anyhow::Context;
use bytes::{Buf, BufMut, BytesMut};

use crate::modules::moqt::names::{FullTrackName, TrackName, TrackNamespace};
use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt},
    moqt::control_plane::control_messages::{
        key_value_pair::{KeyValuePair, find_even, odd_values},
        messages::parameters::{
            authorization_token::AuthorizationToken, content_exists::ContentExists,
            group_order::GroupOrder, track_properties::TrackProperties,
        },
        util,
    },
};

#[derive(Debug, PartialEq)]
#[cfg_attr(test, derive(Clone))]
pub struct Publish {
    pub request_id: u64,
    pub track_namespace_tuple: TrackNamespace,
    pub track_name: TrackName,
    pub track_alias: u64,
    pub content_exists: ContentExists,
    pub forward: bool,
    pub authorization_tokens: Vec<AuthorizationToken>,
    /// Holds the Group Order and the DELIVERY_TIMEOUT and MAX_CACHE_DURATION
    /// parameters of a draft-14 PUBLISH.
    pub track_properties: TrackProperties,
    pub trace_context: Option<TraceContext>,
}

impl Publish {
    pub(crate) fn full_track_name(&self) -> FullTrackName {
        (self.track_namespace_tuple.clone(), self.track_name.clone())
    }

    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let request_id = buf.try_get_varint().context("request id")?;
        let (track_namespace_tuple, track_name) =
            util::get_full_track_name(buf).context("full track name")?;
        let track_alias = buf.try_get_varint().context("track alias")?;
        let group_order_u8 = buf.try_get_u8().context("group order u8")?;
        let group_order = GroupOrder::try_from(group_order_u8).context("group order")?;
        let content_exists = ContentExists::decode(buf)?;

        let forward_u8 = buf.try_get_u8().context("forward u8")?;
        let forward = util::u8_to_bool(forward_u8).context("forward")?;
        let parameters = KeyValuePair::decode_list(buf)?;
        let authorization_tokens = odd_values(&parameters, 0x03)
            .filter_map(|value| AuthorizationToken::decode_parameter(value))
            .collect();
        let mut track_properties = TrackProperties::default();
        track_properties.set_group_order(Some(group_order));
        track_properties.set_delivery_timeout(find_even(&parameters, 0x02));
        track_properties.set_max_cache_duration(find_even(&parameters, 0x04));
        let trace_context = TraceContext::find(&parameters);
        Ok(Self {
            request_id,
            track_namespace_tuple,
            track_name,
            track_alias,
            content_exists,
            forward,
            authorization_tokens,
            track_properties,
            trace_context,
        })
    }

    pub fn encode(&self) -> anyhow::Result<bytes::BytesMut> {
        let mut payload = BytesMut::new();
        payload.put_varint(self.request_id)?;
        util::put_full_track_name(&mut payload, &self.track_namespace_tuple, &self.track_name)?;
        payload.put_varint(self.track_alias)?;
        payload.put_u8(
            self.track_properties
                .group_order()
                .unwrap_or(GroupOrder::Ascending) as u8,
        );
        payload.unsplit(self.content_exists.encode()?);
        payload.put_u8(self.forward as u8);

        let parameters: Vec<KeyValuePair> = self
            .authorization_tokens
            .iter()
            .map(AuthorizationToken::parameter)
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .chain(
                [
                    self.track_properties
                        .delivery_timeout_millis()
                        .map(|value| KeyValuePair::even(0x02, value)),
                    self.track_properties
                        .max_cache_duration()
                        .map(|value| KeyValuePair::even(0x04, value)),
                ]
                .into_iter()
                .flatten(),
            )
            .chain(self.trace_context.as_ref().map(TraceContext::encode))
            .collect();
        payload.unsplit(KeyValuePair::encode_list(&parameters)?);

        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    mod success {
        use crate::modules::moqt::names::{TrackName, TrackNamespace};
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::{TEST_TRACEPARENT, TraceContext};
        use bytes::Bytes;
        use crate::modules::moqt::control_plane::control_messages::key_value_pair::KeyValuePair;
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::track_properties::TrackProperties;
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::content_exists::ContentExists;
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::group_order::GroupOrder;
        use crate::modules::moqt::control_plane::control_messages::messages::{
            parameters::{authorization_token::AuthorizationToken, location::Location},
            publish::Publish,
        };

        fn ordered(group_order: GroupOrder) -> TrackProperties {
            let mut properties = TrackProperties::default();
            properties.set_group_order(Some(group_order));
            properties
        }

        #[test]
        fn packetize_and_depacketize_with_location_and_params() {
            let publish_message = Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["moq", "news"]),
                track_name: TrackName::from("video"),
                track_alias: 2,
                content_exists: ContentExists::True {
                    location: Location {
                        group_id: 10,
                        object_id: 5,
                    },
                },
                forward: true,
                authorization_tokens: vec![],
                track_properties: ordered(GroupOrder::Ascending),
                trace_context: None,
            };

            let buf = publish_message.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);

            let depacketized_message = Publish::decode(&mut buf).unwrap();

            assert_eq!(publish_message.request_id, depacketized_message.request_id);
            assert_eq!(
                publish_message.track_namespace_tuple,
                depacketized_message.track_namespace_tuple
            );
            assert_eq!(publish_message.track_name, depacketized_message.track_name);
            assert_eq!(
                publish_message.track_alias,
                depacketized_message.track_alias
            );
            assert_eq!(
                publish_message.content_exists,
                depacketized_message.content_exists
            );
            assert_eq!(publish_message.forward, depacketized_message.forward);
            assert!(publish_message.authorization_tokens.is_empty());
            assert_eq!(
                publish_message.track_properties,
                depacketized_message.track_properties
            );
        }

        #[test]
        fn packetize_and_depacketize_without_location_or_params() {
            let publish_message = Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["moq"]),
                track_name: TrackName::from("audio"),
                track_alias: 3,
                content_exists: ContentExists::False,
                forward: false,
                authorization_tokens: vec![],
                track_properties: ordered(GroupOrder::Descending),
                trace_context: None,
            };

            let buf = publish_message.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);

            let depacketized_message = Publish::decode(&mut buf).unwrap();

            assert_eq!(publish_message.request_id, depacketized_message.request_id);
            assert_eq!(
                publish_message.track_namespace_tuple,
                depacketized_message.track_namespace_tuple
            );
            assert_eq!(publish_message.track_name, depacketized_message.track_name);
            assert_eq!(
                publish_message.track_alias,
                depacketized_message.track_alias
            );
            assert_eq!(
                publish_message.content_exists,
                depacketized_message.content_exists
            );
            assert_eq!(publish_message.forward, depacketized_message.forward);
            assert!(publish_message.authorization_tokens.is_empty());
            assert_eq!(
                publish_message.track_properties,
                depacketized_message.track_properties
            );
        }

        #[test]
        fn packetize_check_bytes() {
            let publish_message = Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["moq"]),
                track_name: TrackName::from("video"),
                track_alias: 2,
                content_exists: ContentExists::False,
                forward: true,
                authorization_tokens: vec![],
                track_properties: ordered(GroupOrder::Ascending),
                trace_context: None,
            };

            let buf = publish_message.encode().unwrap();

            let expected_bytes = vec![
                1, 1, 3, b'm', b'o', b'q', 5, b'v', b'i', b'd', b'e', b'o', 2, 1, 0, 1, 0,
            ];
            assert_eq!(buf.as_ref(), expected_bytes.as_slice());
        }

        #[test]
        fn packetize_and_depacketize_with_authorization_token() {
            let publish_message = Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["moq"]),
                track_name: TrackName::from("video"),
                track_alias: 2,
                content_exists: ContentExists::False,
                forward: true,
                authorization_tokens: vec![AuthorizationToken::UseValue {
                    token_type: 0,
                    token_value: Bytes::from_static(b"secret"),
                }],
                track_properties: ordered(GroupOrder::Ascending),
                trace_context: None,
            };

            let buf = publish_message.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_message = Publish::decode(&mut buf).unwrap();

            assert_eq!(publish_message.request_id, depacketized_message.request_id);
            assert_eq!(
                publish_message.track_namespace_tuple,
                depacketized_message.track_namespace_tuple
            );
            assert_eq!(publish_message.track_name, depacketized_message.track_name);
            assert_eq!(
                publish_message.track_alias,
                depacketized_message.track_alias
            );
            assert_eq!(
                publish_message.content_exists,
                depacketized_message.content_exists
            );
            assert_eq!(publish_message.forward, depacketized_message.forward);
            assert_eq!(
                publish_message.authorization_tokens,
                depacketized_message.authorization_tokens
            );
            assert_eq!(
                publish_message.track_properties,
                depacketized_message.track_properties
            );
        }

        #[test]
        fn track_properties_held_as_received_are_not_sent() {
            // Arrange: draft-14 has no Track Properties to carry them
            let publish = |other| Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                track_alias: 2,
                content_exists: ContentExists::False,
                forward: true,
                authorization_tokens: vec![],
                trace_context: None,
                track_properties: {
                    let mut properties = TrackProperties::from_pairs(other);
                    properties.set_max_cache_duration(Some(5));
                    properties
                },
            };
            let with = publish(vec![KeyValuePair::even(0x38, 1)]);

            // Act
            let encoded = with.encode().unwrap();

            // Assert
            assert_eq!(encoded, publish(vec![]).encode().unwrap());
        }

        #[test]
        fn trace_context_round_trips() {
            // Arrange
            let message = Publish {
                request_id: 1,
                track_namespace_tuple: TrackNamespace::from(["room"]),
                track_name: TrackName::from("video"),
                track_alias: 2,
                content_exists: ContentExists::False,
                forward: true,
                authorization_tokens: vec![],
                track_properties: ordered(GroupOrder::Ascending),
                trace_context: TraceContext::parse(TEST_TRACEPARENT.as_bytes()),
            };

            // Act
            let bytes = message.encode().unwrap();
            let decoded = Publish::decode(&mut std::io::Cursor::new(&bytes[..])).unwrap();

            // Assert
            assert!(decoded.trace_context.is_some());
            assert_eq!(decoded.trace_context, message.trace_context);
        }
    }
}
