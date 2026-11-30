use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt},
    moqt::control_plane::control_messages::{
        key_value_pair::{KeyValuePair, find_even, odd_values},
        messages::parameters::{
            authorization_token::AuthorizationToken, filter_type::FilterType,
            group_order::GroupOrder,
        },
        util,
    },
};
use anyhow::Context;
use bytes::{Buf, BufMut, BytesMut};

#[derive(Debug, PartialEq)]
#[cfg_attr(test, derive(Clone))]
pub struct Subscribe {
    pub request_id: u64,
    pub track_namespace: Vec<String>,
    pub track_name: String,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub forward: bool,
    pub filter_type: FilterType,
    pub authorization_tokens: Vec<AuthorizationToken>,
    pub delivery_timeout: Option<u64>,
    /// RENDEZVOUS_TIMEOUT (draft-18 §10.2.6) in milliseconds: how long the
    /// subscriber is willing to wait for a publisher to appear. Draft-14 has
    /// no such parameter and sends none.
    pub rendezvous_timeout: Option<u64>,
    /// NEW_GROUP_REQUEST (draft-18 §10.2.13): the largest Group ID the
    /// subscriber knows plus 1, 0 when it knows none. Draft-14 has no such
    /// parameter and sends none.
    pub new_group_request: Option<u64>,
    pub trace_context: Option<TraceContext>,
}

impl Subscribe {
    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let request_id = buf.try_get_varint().context("request id")?;
        let (track_namespace_tuple, track_name) =
            util::get_full_track_name(buf).context("full track name")?;
        let subscriber_priority = buf.try_get_u8().context("subscriber priority")?;
        let group_order_u8 = buf.try_get_u8().context("group order u8")?;
        let group_order = GroupOrder::try_from(group_order_u8).context("group order")?;
        let forward_u8 = buf.try_get_u8().context("forward u8")?;
        let forward = util::u8_to_bool(forward_u8).context("forward")?;
        let filter_type = FilterType::decode(buf)?;
        let parameters = KeyValuePair::decode_list(buf)?;
        let authorization_tokens = odd_values(&parameters, 0x03)
            .filter_map(|value| AuthorizationToken::decode_parameter(value))
            .collect();
        let delivery_timeout = find_even(&parameters, 0x02);
        let trace_context = TraceContext::find(&parameters);

        Ok(Subscribe {
            request_id,
            track_namespace: track_namespace_tuple,
            track_name,
            subscriber_priority,
            group_order,
            forward,
            filter_type,
            authorization_tokens,
            delivery_timeout,
            rendezvous_timeout: None,
            new_group_request: None,
            trace_context,
        })
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        payload.put_varint(self.request_id)?;
        util::put_full_track_name(&mut payload, &self.track_namespace, &self.track_name)?;
        payload.put_u8(self.subscriber_priority);
        payload.put_u8(self.group_order as u8);
        payload.put_u8(self.forward as u8);
        payload.unsplit(self.filter_type.encode()?);
        let parameters: Vec<KeyValuePair> = self
            .authorization_tokens
            .iter()
            .map(AuthorizationToken::parameter)
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .chain(
                self.delivery_timeout
                    .map(|value| KeyValuePair::even(0x02, value)),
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
        use bytes::BytesMut;

        use crate::modules::moqt::control_plane::control_messages::messages::{
            parameters::{
                authorization_token::AuthorizationToken,
                filter_type::FilterType,
                group_order::GroupOrder,
                location::Location,
                trace_context::{TEST_TRACEPARENT, TraceContext},
            },
            subscribe::Subscribe,
        };
        use bytes::Bytes;

        #[test]
        fn packetize_latest_group() {
            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Ascending;
            let forward = false;
            let filter_type = FilterType::NextGroupStart;

            let subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            let buf = subscribe.encode().unwrap();

            let expected_bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                1,   // Group Order (8): Ascending
                0,   // Forward(8)
                1,   // Filter Type (i): NextGroupStart
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            assert_eq!(buf.as_ref(), expected_bytes_array.as_slice());
        }

        #[test]
        fn packetize_absolute_start() {
            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Descending;
            let forward = false;
            let filter_type = FilterType::AbsoluteStart {
                location: Location {
                    group_id: 10,
                    object_id: 20,
                },
            };

            let subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            let buf = subscribe.encode().unwrap();

            let expected_bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                2,   // Group Order (8): Descending
                0,   // Forward(8)
                3,   // Filter Type (i): AbsoluteStart
                10,  // Location: group id (i)
                20,  // Location: object id (i)
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            assert_eq!(buf.as_ref(), expected_bytes_array.as_slice());
        }

        #[test]
        fn packetize_absolute_range() {
            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Ascending;
            let forward = true;
            let filter_type = FilterType::AbsoluteRange {
                location: Location {
                    group_id: 10,
                    object_id: 20,
                },
                end_group: 10,
            };

            let subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            let buf = subscribe.encode().unwrap();

            let expected_bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                1,   // Group Order (8): Ascending
                1,   // Forward(8)
                4,   // Filter Type (i): AbsoluteRange
                10,  // Location: group id (i)
                20,  // Location: object id (i)
                10,  // End Group (i)
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            assert_eq!(buf.as_ref(), expected_bytes_array.as_slice());
        }

        #[test]
        fn depacketize_latest_group() {
            let bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                1,   // Group Order (8): Ascending
                1,   // Forward(8)
                1,   // Filter Type (i): NextGroupStart
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            let mut buf = BytesMut::with_capacity(bytes_array.len());
            buf.extend_from_slice(&bytes_array);
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_subscribe = Subscribe::decode(&mut buf).unwrap();

            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Ascending;
            let forward = true;
            let filter_type = FilterType::NextGroupStart;
            let expected_subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            assert_eq!(depacketized_subscribe, expected_subscribe);
        }

        #[test]
        fn depacketize_absolute_start() {
            let bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                1,   // Group Order (8): Ascending
                0,   // Forward(8)
                3,   // Filter Type (i): AbsoluteStart
                5,   // Location: group id (i)
                10,  // Location: object id (i)
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            let mut buf = BytesMut::with_capacity(bytes_array.len());
            buf.extend_from_slice(&bytes_array);
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_subscribe = Subscribe::decode(&mut buf).unwrap();

            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Ascending;
            let forward = false;
            let filter_type = FilterType::AbsoluteStart {
                location: Location {
                    group_id: 5,
                    object_id: 10,
                },
            };
            let expected_subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            assert_eq!(depacketized_subscribe, expected_subscribe);
        }

        #[test]
        fn depacketize_absolute_range() {
            let bytes_array = [
                0, // Request ID (i)
                2, // Track Namespace(tuple): Number of elements
                4, // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                4,   // Track Namespace(b): Length
                116, 101, 115, 116, // Track Namespace(b): Value("test")
                10,  // Track Name (b): Length
                116, 114, 97, 99, 107, 95, 110, 97, 109,
                101, // Track Name (b): Value("track_name")
                0,   // Subscriber Priority (8)
                1,   // Group Order (8): Ascending
                0,   // Forward(8)
                4,   // Filter Type (i): AbsoluteRange
                5,   // Location: group id (i)
                10,  // Location: object id (i)
                10,  // End Group (i)
                0,   // Track Request Parameters (..): Number of Parameters
            ];
            let mut buf = BytesMut::with_capacity(bytes_array.len());
            buf.extend_from_slice(&bytes_array);
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_subscribe = Subscribe::decode(&mut buf);
            let depacketized_subscribe = match depacketized_subscribe {
                Ok(s) => s,
                Err(error) => {
                    panic!("Failed to depacketize: {error:#}")
                }
            };

            let request_id = 0;
            let track_namespace = Vec::from(["test".to_string(), "test".to_string()]);
            let track_name = "track_name".to_string();
            let subscriber_priority = 0;
            let group_order = GroupOrder::Ascending;
            let forward = false;
            let filter_type = FilterType::AbsoluteRange {
                location: Location {
                    group_id: 5,
                    object_id: 10,
                },
                end_group: 10,
            };

            let expected_subscribe = Subscribe {
                request_id,
                track_namespace,
                track_name,
                subscriber_priority,
                group_order,
                forward,
                filter_type,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };
            assert_eq!(depacketized_subscribe, expected_subscribe);
        }

        #[test]
        fn packetize_and_depacketize_with_authorization_token() {
            let subscribe = Subscribe {
                request_id: 7,
                track_namespace: vec!["test".to_string()],
                track_name: "track_name".to_string(),
                subscriber_priority: 1,
                group_order: GroupOrder::Ascending,
                forward: true,
                filter_type: FilterType::LargestObject,
                authorization_tokens: vec![AuthorizationToken::UseValue {
                    token_type: 0,
                    token_value: Bytes::from_static(b"secret"),
                }],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: None,
                new_group_request: None,
            };

            let buf = subscribe.encode().unwrap();
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_subscribe = Subscribe::decode(&mut buf).unwrap();

            assert_eq!(depacketized_subscribe, subscribe);
        }

        #[test]
        fn trace_context_round_trips() {
            // Arrange
            let message = Subscribe {
                request_id: 1,
                track_namespace: vec!["room".to_string()],
                track_name: "video".to_string(),
                subscriber_priority: 0,
                group_order: GroupOrder::Ascending,
                forward: true,
                filter_type: FilterType::LargestObject,
                authorization_tokens: vec![],
                delivery_timeout: None,
                rendezvous_timeout: None,
                trace_context: TraceContext::parse(TEST_TRACEPARENT.as_bytes()),
                new_group_request: None,
            };

            // Act
            let bytes = message.encode().unwrap();
            let decoded = Subscribe::decode(&mut std::io::Cursor::new(&bytes[..])).unwrap();

            // Assert
            assert!(decoded.trace_context.is_some());
            assert_eq!(decoded.trace_context, message.trace_context);
        }
    }

    mod properties {
        use proptest::prelude::*;

        use super::super::Subscribe;
        use crate::modules::test_support::control_message_strategies;

        proptest! {
            #[test]
            fn decoding_an_encoded_message_gives_it_back(message in control_message_strategies::subscribe()) {
                // Arrange
                let bytes = message.encode().unwrap();
                let mut cursor = std::io::Cursor::new(&bytes[..]);

                // Act
                let decoded = Subscribe::decode(&mut cursor).unwrap();

                // Assert: every byte is read, as the frame's Message Length requires
                prop_assert_eq!(decoded, message);
                prop_assert_eq!(cursor.position(), bytes.len() as u64);
            }
        }
    }
}
