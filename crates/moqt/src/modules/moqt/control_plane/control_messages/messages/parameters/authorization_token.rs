use anyhow::Context;
use std::fmt;

use bytes::{Buf, Bytes};

use crate::modules::{
    extensions::{buf_get_ext::BufGetExt, buf_put_ext::BufPutExt, wire_enum::wire_enum},
    moqt::control_plane::control_messages::key_value_pair::KeyValuePair,
};

wire_enum! {
    #[derive(Debug, Clone, PartialEq, Eq, Copy)]
    enum AliasType: u64 {
        Delete = 0x00,
        Register = 0x01,
        UseAlias = 0x02,
        UseValue = 0x03,
    }
}

#[derive(Clone, PartialEq)]
pub enum AuthorizationToken {
    Delete {
        token_alias: u64,
    },
    Register {
        token_alias: u64,
        token_type: u64,
        token_value: Bytes,
    },
    UseAlias {
        token_alias: u64,
    },
    UseValue {
        token_type: u64,
        token_value: Bytes,
    },
}

impl fmt::Debug for AuthorizationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delete { token_alias } => f
                .debug_struct("Delete")
                .field("token_alias", token_alias)
                .finish(),
            Self::Register {
                token_alias,
                token_type,
                token_value,
            } => f
                .debug_struct("Register")
                .field("token_alias", token_alias)
                .field("token_type", token_type)
                .field("token_value", &RedactedTokenValue(token_value.len()))
                .finish(),
            Self::UseAlias { token_alias } => f
                .debug_struct("UseAlias")
                .field("token_alias", token_alias)
                .finish(),
            Self::UseValue {
                token_type,
                token_value,
            } => f
                .debug_struct("UseValue")
                .field("token_type", token_type)
                .field("token_value", &RedactedTokenValue(token_value.len()))
                .finish(),
        }
    }
}

struct RedactedTokenValue(usize);

impl fmt::Debug for RedactedTokenValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes redacted>", self.0)
    }
}

impl AuthorizationToken {
    pub fn use_value_utf8(value: &str) -> Self {
        Self::UseValue {
            token_type: 0,
            token_value: Bytes::copy_from_slice(value.as_bytes()),
        }
    }

    pub fn decode(buf: &mut std::io::Cursor<&[u8]>) -> anyhow::Result<Self> {
        let token_alias = buf.try_get_varint().context("alias type")?;
        if let Ok(token_alias) = AliasType::try_from(token_alias) {
            match token_alias {
                AliasType::Delete => {
                    let token_alias = buf.try_get_varint().context("token alias")?;
                    Ok(AuthorizationToken::Delete { token_alias })
                }
                AliasType::Register => {
                    let token_alias = buf.try_get_varint().context("token alias")?;
                    let token_type = buf.try_get_varint().context("token type")?;
                    let token_value = buf.copy_to_bytes(buf.remaining());
                    Ok(AuthorizationToken::Register {
                        token_alias,
                        token_type,
                        token_value,
                    })
                }
                AliasType::UseAlias => {
                    let token_alias = buf.try_get_varint().context("token alias")?;
                    Ok(AuthorizationToken::UseAlias { token_alias })
                }
                AliasType::UseValue => {
                    let token_type = buf.try_get_varint().context("token type")?;
                    let token_value = buf.copy_to_bytes(buf.remaining());
                    Ok(AuthorizationToken::UseValue {
                        token_type,
                        token_value,
                    })
                }
            }
        } else {
            anyhow::bail!("Invalid alias type: {}", token_alias)
        }
    }

    pub(crate) fn decode_parameter(value: &[u8]) -> Option<Self> {
        Self::decode(&mut std::io::Cursor::new(value))
            .inspect_err(|error| {
                tracing::warn!(error = %format!("{error:#}"), "dropping a malformed authorization token")
            })
            .ok()
    }

    pub(crate) fn parameter(&self) -> anyhow::Result<KeyValuePair> {
        Ok(KeyValuePair::odd(0x03, self.encode()?.freeze()))
    }

    pub fn encode(&self) -> anyhow::Result<bytes::BytesMut> {
        match self {
            AuthorizationToken::Delete { token_alias } => {
                let mut buf = bytes::BytesMut::new();
                buf.put_varint(AliasType::Delete as u64)?;
                buf.put_varint(*token_alias)?;
                Ok(buf)
            }
            AuthorizationToken::Register {
                token_alias,
                token_type,
                token_value,
            } => {
                let mut buf = bytes::BytesMut::new();
                buf.put_varint(AliasType::Register as u64)?;
                buf.put_varint(*token_alias)?;
                buf.put_varint(*token_type)?;
                buf.extend_from_slice(token_value);
                Ok(buf)
            }
            AuthorizationToken::UseAlias { token_alias } => {
                let mut buf = bytes::BytesMut::new();
                buf.put_varint(AliasType::UseAlias as u64)?;
                buf.put_varint(*token_alias)?;
                Ok(buf)
            }
            AuthorizationToken::UseValue {
                token_type,
                token_value,
            } => {
                let mut buf = bytes::BytesMut::new();
                buf.put_varint(AliasType::UseValue as u64)?;
                buf.put_varint(*token_type)?;
                buf.extend_from_slice(token_value);
                Ok(buf)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::modules::test_support::control_message_strategies::draft14_authorization_token;

    const TOKEN: &str = "eyJhbGciOiJFUzI1NiJ9.payload.signature";

    #[test]
    fn debug_output_of_a_use_value_token_hides_the_value() {
        // Arrange
        let token = AuthorizationToken::use_value_utf8(TOKEN);

        // Act
        let debug = format!("{token:?}");

        // Assert
        assert_eq!(
            debug,
            format!(
                "UseValue {{ token_type: 0, token_value: <{} bytes redacted> }}",
                TOKEN.len()
            )
        );
    }

    #[test]
    fn debug_output_of_a_register_token_hides_the_value() {
        // Arrange
        let token = AuthorizationToken::Register {
            token_alias: 1,
            token_type: 0,
            token_value: Bytes::from_static(TOKEN.as_bytes()),
        };

        // Act
        let debug = format!("{token:?}");

        // Assert
        assert!(!debug.contains(TOKEN), "{debug}");
    }

    #[test]
    fn a_delete_token_is_its_alias_type_and_alias() {
        // Arrange: §9.2.1.1, Alias Type DELETE (0x0), then Token Alias 64 as a 2-byte varint
        let wire = [0x00, 0x40, 0x40];
        let token = AuthorizationToken::Delete { token_alias: 64 };

        // Act
        let encoded = token.encode().unwrap();
        let decoded = AuthorizationToken::decode(&mut std::io::Cursor::new(&wire[..])).unwrap();

        // Assert
        assert_eq!(&encoded[..], &wire);
        assert_eq!(decoded, token);
    }

    proptest! {
        #[test]
        fn every_token_decodes_to_itself(token in draft14_authorization_token()) {
            // Act
            let encoded = token.encode().unwrap();
            let decoded = AuthorizationToken::decode(&mut std::io::Cursor::new(&encoded[..]));

            // Assert
            prop_assert_eq!(decoded.unwrap(), token);
        }
    }
}
