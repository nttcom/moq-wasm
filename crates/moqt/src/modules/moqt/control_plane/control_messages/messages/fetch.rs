use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::RangeFilters;
use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TraceContext;
use crate::modules::moqt::control_plane::control_messages::util;
use anyhow::Context;
use bytes::{Buf, BufMut, BytesMut};

use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt, wire_enum::wire_enum},
    moqt::control_plane::control_messages::{
        key_value_pair::{KeyValuePair, odd_values},
        messages::parameters::{
            authorization_token::AuthorizationToken, group_order::GroupOrder, location::Location,
        },
    },
};

wire_enum! {
    #[derive(Debug, Clone)]
    enum FetchTypeValue: u64 {
        Standalone = 0x1,
        RelativeJoining = 0x2,
        AbsoluteJoining = 0x3,
    }
}

/// Fetch Type plus its type-specific fields from the FETCH message
/// (draft-14 §9.16): the wire's Fetch Type (i) discriminant merged with the
/// Standalone/Joining Fetch structure it selects.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchParams {
    Standalone {
        track_namespace: TrackNamespace,
        track_name: TrackName,
        start_location: Location,
        end_location: Location,
    },
    RelativeJoining {
        joining_request_id: u64,
        joining_start: u64,
    },
    AbsoluteJoining {
        joining_request_id: u64,
        joining_start: u64,
    },
}

impl FetchParams {
    fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let fetch_type_value = buf.try_get_varint().context("fetch type")?;
        let wire_type = FetchTypeValue::try_from(fetch_type_value).context("fetch type value")?;
        match wire_type {
            FetchTypeValue::Standalone => {
                let (track_namespace, track_name) =
                    util::get_full_track_name(buf).context("full track name")?;
                let start_location = Location::decode(buf)?;
                let end_location = Location::decode(buf)?;
                Ok(FetchParams::Standalone {
                    track_namespace,
                    track_name,
                    start_location,
                    end_location,
                })
            }
            FetchTypeValue::RelativeJoining => {
                let joining_request_id = buf.try_get_varint().context("joining request id")?;
                let joining_start = buf.try_get_varint().context("joining start")?;
                Ok(FetchParams::RelativeJoining {
                    joining_request_id,
                    joining_start,
                })
            }
            FetchTypeValue::AbsoluteJoining => {
                let joining_request_id = buf.try_get_varint().context("joining request id")?;
                let joining_start = buf.try_get_varint().context("joining start")?;
                Ok(FetchParams::AbsoluteJoining {
                    joining_request_id,
                    joining_start,
                })
            }
        }
    }

    fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        match self {
            FetchParams::Standalone {
                track_namespace,
                track_name,
                start_location,
                end_location,
            } => {
                payload.put_varint(FetchTypeValue::Standalone as u64)?;
                util::put_full_track_name(&mut payload, track_namespace, track_name)?;
                payload.unsplit(start_location.encode()?);
                payload.unsplit(end_location.encode()?);
            }
            FetchParams::RelativeJoining {
                joining_request_id,
                joining_start,
            } => {
                payload.put_varint(FetchTypeValue::RelativeJoining as u64)?;
                payload.put_varint(*joining_request_id)?;
                payload.put_varint(*joining_start)?;
            }
            FetchParams::AbsoluteJoining {
                joining_request_id,
                joining_start,
            } => {
                payload.put_varint(FetchTypeValue::AbsoluteJoining as u64)?;
                payload.put_varint(*joining_request_id)?;
                payload.put_varint(*joining_start)?;
            }
        }
        Ok(payload)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    pub request_id: u64,
    pub subscriber_priority: u8,
    pub group_order: GroupOrder,
    pub fetch_params: FetchParams,
    pub authorization_tokens: Vec<AuthorizationToken>,
    /// FILL_TIMEOUT in milliseconds (draft-18 §10.2.5); draft-14 has none.
    pub fill_timeout: Option<u64>,
    pub trace_context: Option<TraceContext>,
    /// draft-23 §3.3.2; other drafts have none.
    pub range_filters: RangeFilters,
}

impl Fetch {
    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let request_id = buf.try_get_varint().context("request id")?;
        let subscriber_priority = buf.try_get_u8().context("subscriber priority")?;
        let group_order_u8 = buf.try_get_u8().context("group order u8")?;
        let group_order = GroupOrder::try_from(group_order_u8).context("group order")?;
        let fetch_params = FetchParams::decode(buf)?;
        let parameters = KeyValuePair::decode_list(buf)?;
        let authorization_tokens = odd_values(&parameters, 0x03)
            .filter_map(|value| AuthorizationToken::decode_parameter(value))
            .collect();
        let trace_context = TraceContext::find(&parameters);
        Ok(Fetch {
            request_id,
            subscriber_priority,
            group_order,
            fetch_params,
            authorization_tokens,
            fill_timeout: None,
            trace_context,
            range_filters: Default::default(),
        })
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut payload = BytesMut::new();
        payload.put_varint(self.request_id)?;
        payload.put_u8(self.subscriber_priority);
        payload.put_u8(self.group_order as u8);
        payload.unsplit(self.fetch_params.encode()?);
        let parameters: Vec<KeyValuePair> = self
            .authorization_tokens
            .iter()
            .map(AuthorizationToken::parameter)
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .chain(self.trace_context.as_ref().map(TraceContext::encode))
            .collect();
        payload.unsplit(KeyValuePair::encode_list(&parameters)?);
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    mod success {
        use crate::modules::moqt::control_plane::control_messages::messages::parameters::trace_context::TEST_TRACEPARENT;
        use super::super::*;

        #[test]
        fn standalone_round_trip() {
            let fetch = Fetch {
                request_id: 1,
                subscriber_priority: 0,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["test", "ns"]),
                    track_name: TrackName::from("track"),
                    start_location: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_location: Location {
                        group_id: 10,
                        object_id: 0,
                    },
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            let buf = fetch.encode().unwrap();
            let mut cursor = std::io::Cursor::new(&buf[..]);
            let result = Fetch::decode(&mut cursor).unwrap();
            assert_eq!(result, fetch);
        }

        #[test]
        fn standalone_packetize() {
            let fetch = Fetch {
                request_id: 1,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["a"]),
                    track_name: TrackName::from("b"),
                    start_location: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_location: Location {
                        group_id: 5,
                        object_id: 0,
                    },
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            let result = fetch.encode().unwrap();
            let expected = [1, 128, 1, 1, 1, 1, b'a', 1, b'b', 0, 0, 5, 0, 0];
            assert_eq!(result.as_ref(), expected.as_slice());
        }

        #[test]
        fn standalone_depacketize() {
            let bytes = [1, 128, 1, 1, 1, 1, b'a', 1, b'b', 0, 0, 5, 0, 0];
            let mut cursor = std::io::Cursor::new(&bytes[..]);
            let result = Fetch::decode(&mut cursor).unwrap();
            let expected = Fetch {
                request_id: 1,
                subscriber_priority: 128,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::Standalone {
                    track_namespace: TrackNamespace::from(["a"]),
                    track_name: TrackName::from("b"),
                    start_location: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_location: Location {
                        group_id: 5,
                        object_id: 0,
                    },
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            assert_eq!(result, expected);
        }

        #[test]
        fn relative_joining_packetize() {
            let fetch = Fetch {
                request_id: 5,
                subscriber_priority: 0,
                group_order: GroupOrder::Descending,
                fetch_params: FetchParams::RelativeJoining {
                    joining_request_id: 3,
                    joining_start: 2,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            let result = fetch.encode().unwrap();
            let expected = [5, 0, 2, 2, 3, 2, 0];
            assert_eq!(result.as_ref(), expected.as_slice());
        }

        #[test]
        fn relative_joining_depacketize() {
            let bytes = [5, 0, 2, 2, 3, 2, 0];
            let mut cursor = std::io::Cursor::new(&bytes[..]);
            let result = Fetch::decode(&mut cursor).unwrap();
            let expected = Fetch {
                request_id: 5,
                subscriber_priority: 0,
                group_order: GroupOrder::Descending,
                fetch_params: FetchParams::RelativeJoining {
                    joining_request_id: 3,
                    joining_start: 2,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            assert_eq!(result, expected);
        }

        #[test]
        fn absolute_joining_packetize() {
            let fetch = Fetch {
                request_id: 7,
                subscriber_priority: 0,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::AbsoluteJoining {
                    joining_request_id: 4,
                    joining_start: 100,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            let result = fetch.encode().unwrap();
            let expected = [7, 0, 1, 3, 4, 64, 100, 0];
            assert_eq!(result.as_ref(), expected.as_slice());
        }

        #[test]
        fn absolute_joining_depacketize() {
            let bytes = [7, 0, 1, 3, 4, 64, 100, 0];
            let mut cursor = std::io::Cursor::new(&bytes[..]);
            let result = Fetch::decode(&mut cursor).unwrap();
            let expected = Fetch {
                request_id: 7,
                subscriber_priority: 0,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::AbsoluteJoining {
                    joining_request_id: 4,
                    joining_start: 100,
                },
                authorization_tokens: vec![],
                fill_timeout: None,
                trace_context: None,
                range_filters: Default::default(),
            };
            assert_eq!(result, expected);
        }

        #[test]
        fn trace_context_round_trips() {
            // Arrange
            let message = Fetch {
                request_id: 1,
                subscriber_priority: 0,
                group_order: GroupOrder::Ascending,
                fetch_params: FetchParams::RelativeJoining {
                    joining_request_id: 0,
                    joining_start: 1,
                },
                authorization_tokens: vec![],
                trace_context: TraceContext::parse(TEST_TRACEPARENT.as_bytes()),
                fill_timeout: None,
                range_filters: Default::default(),
            };

            // Act
            let bytes = message.encode().unwrap();
            let decoded = Fetch::decode(&mut std::io::Cursor::new(&bytes[..])).unwrap();

            // Assert
            assert!(decoded.trace_context.is_some());
            assert_eq!(decoded.trace_context, message.trace_context);
        }
    }

    mod failure {
        use super::super::*;

        #[test]
        fn invalid_fetch_type() {
            let bytes = [1, 0, 1, 4];
            let mut cursor = std::io::Cursor::new(&bytes[..]);
            assert!(Fetch::decode(&mut cursor).is_err());
        }

        #[test]
        fn invalid_group_order() {
            let bytes = [1, 0, 3];
            let mut cursor = std::io::Cursor::new(&bytes[..]);
            assert!(Fetch::decode(&mut cursor).is_err());
        }
    }
}
