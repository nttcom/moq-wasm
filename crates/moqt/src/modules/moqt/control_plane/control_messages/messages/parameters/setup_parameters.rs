use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt, wire_enum::wire_enum},
    moqt::control_plane::control_messages::{
        key_value_pair::{KeyValuePair, VariantType},
        messages::parameters::{
            authorization_token::AuthorizationToken, trace_context::TraceContext,
        },
    },
};
use anyhow::Context;
use bytes::{Bytes, BytesMut};

wire_enum! {
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum SetupParameterType: u8 {
        Path = 0x01,
        MaxRequestID = 0x02,
        AuthorizationToken = 0x03,
        MaxAuthTokenCacheSize = 0x04,
        Authority = 0x05,
        MOQTimplementation = 0x07,
    }
}

/// The TRACE_CONTEXT Setup Option, not in draft-14: an odd type whose
/// presence says the sender reads the TRACE_CONTEXT request parameter (see
/// `TraceContext`). Its value is empty, or in CLIENT_SETUP the traceparent of
/// the client's connect span, which a server that does not know the option
/// ignores (draft-14 §9.3).
const TRACE_CONTEXT: u64 = 0x1fff;

#[derive(Debug, Clone, PartialEq)]
pub struct SetupParameter {
    pub path: Option<String>,
    pub max_request_id: u64,
    pub authorization_token: Vec<AuthorizationToken>,
    pub max_auth_token_cache_size: Option<u64>,
    pub authority: Option<String>,
    pub moq_implementation: Option<String>,
    pub trace_context: bool,
    pub traceparent: Option<TraceContext>,
}

fn bytes_value(kv_pairs: &[KeyValuePair], key: u64) -> Option<&Bytes> {
    kv_pairs
        .iter()
        .find(|kv_pair| kv_pair.key == key)
        .map(|kv_pair| match &kv_pair.value {
            VariantType::Odd(value) => value,
            VariantType::Even(_) => {
                unreachable!("`KeyValuePair::decode` reads the value of an odd type as bytes")
            }
        })
}

impl SetupParameter {
    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let mut kv_pairs = Vec::new();
        let number_of_parameters = buf.try_get_varint().context("number of parameters")?;
        for _ in 0..number_of_parameters {
            let key_value_pair = KeyValuePair::decode(buf)?;
            kv_pairs.push(key_value_pair);
        }
        let path =
            bytes_value(&kv_pairs, 0x01).map(|value| String::from_utf8_lossy(value).into_owned());
        let max_request_id = kv_pairs
            .iter()
            .find(|kv_pair| kv_pair.key == 0x02)
            .map(|kv_pair| match kv_pair.value {
                VariantType::Odd(_) => unreachable!(),
                VariantType::Even(value) => value,
            })
            .unwrap_or(0);
        let authorization_token = kv_pairs
            .iter()
            .filter(|kv_pair| kv_pair.key == 0x03)
            .filter_map(|kv_pair| match &kv_pair.value {
                VariantType::Odd(value) => AuthorizationToken::decode_parameter(value),
                VariantType::Even(_) => unreachable!(),
            })
            .collect();
        let max_auth_token_cache_size =
            kv_pairs
                .iter()
                .find(|kv_pair| kv_pair.key == 0x04)
                .map(|kv_pair| match kv_pair.value {
                    VariantType::Odd(_) => unreachable!(),
                    VariantType::Even(value) => value,
                });
        let authority =
            bytes_value(&kv_pairs, 0x05).map(|value| String::from_utf8_lossy(value).into_owned());
        let moq_implementation =
            bytes_value(&kv_pairs, 0x07).map(|value| String::from_utf8_lossy(value).into_owned());
        let trace_context = kv_pairs.iter().any(|kv_pair| kv_pair.key == TRACE_CONTEXT);
        let traceparent = TraceContext::find(&kv_pairs);

        Ok(SetupParameter {
            path,
            max_request_id,
            authorization_token,
            max_auth_token_cache_size,
            authority,
            moq_implementation,
            trace_context,
            traceparent,
        })
    }

    pub fn encode(&self) -> anyhow::Result<BytesMut> {
        let mut buf = BytesMut::new();
        let mut number_of_parameters = 0;

        if let Some(path) = &self.path {
            buf.unsplit(
                KeyValuePair {
                    key: SetupParameterType::Path as u64,
                    value: VariantType::Odd(Bytes::from(path.clone().into_bytes())),
                }
                .encode()?,
            );
            number_of_parameters += 1;
        }
        buf.unsplit(
            KeyValuePair {
                key: SetupParameterType::MaxRequestID as u64,
                value: VariantType::Even(self.max_request_id),
            }
            .encode()?,
        );
        number_of_parameters += 1;
        for authorization_token in &self.authorization_token {
            let auth_token = authorization_token.encode()?;
            buf.unsplit(
                KeyValuePair {
                    key: SetupParameterType::AuthorizationToken as u64,
                    value: VariantType::Odd(auth_token.into()),
                }
                .encode()?,
            );
            number_of_parameters += 1;
        }
        if let Some(max_auth_token_cache_size) = &self.max_auth_token_cache_size {
            buf.unsplit(
                KeyValuePair {
                    key: SetupParameterType::MaxAuthTokenCacheSize as u64,
                    value: VariantType::Even(*max_auth_token_cache_size),
                }
                .encode()?,
            );
            number_of_parameters += 1;
        }
        if let Some(authority) = &self.authority {
            buf.unsplit(
                KeyValuePair {
                    key: SetupParameterType::Authority as u64,
                    value: VariantType::Odd(Bytes::from(authority.clone().into_bytes())),
                }
                .encode()?,
            );
            number_of_parameters += 1;
        }
        if let Some(moq_implementation) = &self.moq_implementation {
            buf.unsplit(
                KeyValuePair {
                    key: SetupParameterType::MOQTimplementation as u64,
                    value: VariantType::Odd(Bytes::from(moq_implementation.clone().into_bytes())),
                }
                .encode()?,
            );
            number_of_parameters += 1;
        }
        if self.trace_context {
            let option = match &self.traceparent {
                Some(traceparent) => traceparent.encode(),
                None => KeyValuePair::odd(TRACE_CONTEXT, Bytes::new()),
            };
            buf.unsplit(option.encode()?);
            number_of_parameters += 1;
        }
        let mut result_bytes = BytesMut::new();
        result_bytes.put_varint(number_of_parameters)?;
        result_bytes.unsplit(buf);
        Ok(result_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::SetupParameter;

    #[test]
    fn a_path_or_authority_that_is_not_utf8_is_read_with_the_bytes_replaced() {
        // Arrange: PATH and AUTHORITY whose values are the byte 0xff
        let bytes = [2, 0x01, 1, 0xff, 0x05, 1, 0xff];

        // Act
        let decoded = SetupParameter::decode(&mut std::io::Cursor::new(&bytes[..])).unwrap();

        // Assert: U+FFFD fails the URI syntax check with MALFORMED_PATH / MALFORMED_AUTHORITY
        assert_eq!(decoded.path.as_deref(), Some("\u{fffd}"));
        assert_eq!(decoded.authority.as_deref(), Some("\u{fffd}"));
    }

    #[test]
    fn an_implementation_that_is_not_utf8_is_read_with_the_bytes_replaced() {
        // Arrange
        let bytes = [1, 0x07, 2, b'm', 0xff];

        // Act
        let decoded = SetupParameter::decode(&mut std::io::Cursor::new(&bytes[..])).unwrap();

        // Assert
        assert_eq!(decoded.moq_implementation.as_deref(), Some("m\u{fffd}"));
    }

    mod success {
        use bytes::{Bytes, BytesMut};

        use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
            authorization_token::AuthorizationToken,
            setup_parameters::SetupParameter,
            trace_context::{TEST_TRACEPARENT, TraceContext},
        };

        #[test]
        fn encode() {
            let token = AuthorizationToken::Register {
                token_alias: 1,
                token_type: 2,
                token_value: Bytes::from(vec![b't', b'o', b'k', b'e', b'n']),
            };
            let setup_parameter = SetupParameter {
                max_request_id: 2000,
                path: Some("path".to_string()),
                authorization_token: vec![token],
                max_auth_token_cache_size: Some(10),
                authority: Some("auth".to_string()),
                moq_implementation: Some("MOQ-WASM".to_string()),
                trace_context: false,
                traceparent: None,
            };

            let buf = setup_parameter.encode().unwrap();

            let expected_bytes_array = [
                6, 1, 4, b'p', b'a', b't', b'h', 2, 71, 208, 3, 8, 1, 1, 2, b't', b'o', b'k', b'e',
                b'n', 4, 10, 5, 4, b'a', b'u', b't', b'h', 7, 8, 77, 79, 81, 45, 87, 65, 83, 77,
            ];

            assert_eq!(buf.as_ref(), expected_bytes_array);
        }

        #[test]
        fn decode() {
            let bytes_array = [
                6, 1, 4, b'p', b'a', b't', b'h', 2, 71, 208, 3, 8, 1, 1, 2, b't', b'o', b'k', b'e',
                b'n', 4, 10, 5, 4, b'a', b'u', b't', b'h', 7, 8, 77, 79, 81, 45, 87, 65, 83, 77,
            ];
            let mut buf = BytesMut::with_capacity(bytes_array.len());
            buf.extend_from_slice(&bytes_array);
            let mut buf = std::io::Cursor::new(&buf[..]);
            let depacketized_setup_parameter = SetupParameter::decode(&mut buf).unwrap();
            assert_eq!(depacketized_setup_parameter.max_request_id, 2000);
            assert_eq!(depacketized_setup_parameter.path, Some("path".to_string()));
            assert_eq!(depacketized_setup_parameter.authorization_token.len(), 1);
            assert_eq!(
                depacketized_setup_parameter.max_auth_token_cache_size,
                Some(10)
            );
            assert_eq!(
                depacketized_setup_parameter.authority,
                Some("auth".to_string())
            );
            assert_eq!(
                depacketized_setup_parameter.moq_implementation,
                Some("MOQ-WASM".to_string())
            );
        }

        #[test]
        fn trace_context_round_trips() {
            // Arrange
            let setup_parameter = SetupParameter {
                max_request_id: 0,
                path: None,
                authorization_token: vec![],
                max_auth_token_cache_size: None,
                authority: None,
                moq_implementation: None,
                trace_context: true,
                traceparent: None,
            };

            // Act
            let buf = setup_parameter.encode().unwrap();
            let decoded = SetupParameter::decode(&mut std::io::Cursor::new(&buf[..])).unwrap();

            // Assert
            assert_eq!(buf.as_ref(), [2, 2, 0, 0x5f, 0xff, 0,]);
            assert!(decoded.trace_context);
        }

        #[test]
        fn a_traceparent_rides_in_the_trace_context_option() {
            // Arrange
            let traceparent = TraceContext::parse(TEST_TRACEPARENT.as_bytes());
            let setup_parameter = SetupParameter {
                max_request_id: 0,
                path: None,
                authorization_token: vec![],
                max_auth_token_cache_size: None,
                authority: None,
                moq_implementation: None,
                trace_context: true,
                traceparent: traceparent.clone(),
            };

            // Act
            let buf = setup_parameter.encode().unwrap();
            let decoded = SetupParameter::decode(&mut std::io::Cursor::new(&buf[..])).unwrap();

            // Assert
            assert!(decoded.trace_context);
            assert_eq!(decoded.traceparent, traceparent);
        }
    }
}
