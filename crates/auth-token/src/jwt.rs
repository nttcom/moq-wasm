use std::time::Duration;

#[cfg(feature = "hmac")]
use aws_lc_rs::hmac;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
#[cfg(feature = "hmac")]
use serde::Serialize;
use serde_json::{Map, Value};
#[cfg(feature = "hmac")]
use thiserror::Error;

use crate::Claims;

#[cfg(feature = "hmac")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SignatureError {
    #[error("token is not a compact JWS")]
    MalformedToken,
    #[error("token is not HS256-signed with the secret")]
    InvalidSignature,
}

#[cfg(feature = "hmac")]
pub fn sign_token(claims: &impl Serialize, secret: &str) -> anyhow::Result<String> {
    let payload = serde_json::to_vec(claims)?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#),
        URL_SAFE_NO_PAD.encode(payload)
    );
    let tag = hmac::sign(&hmac_key(secret), signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(tag.as_ref())
    ))
}

pub fn decode_unverified_payload(token: &str) -> Option<Map<String, Value>> {
    let [_, payload, _] = split_compact(token)?;
    decode_json_object(payload)
}

/// `token`'s claims, read without verifying its signature; `None` for what is
/// not a JWT with an `appId` claim.
pub fn decode_unverified_claims(token: &str) -> Option<Claims> {
    serde_json::from_value(Value::Object(decode_unverified_payload(token)?)).ok()
}

/// Whether `token`'s `exp` is at most `margin` after `now` (Unix seconds),
/// read without verifying the signature. A token without a readable `exp`
/// counts as expiring.
pub fn expires_within(token: &str, margin: Duration, now: u64) -> bool {
    decode_unverified_payload(token)
        .and_then(|claims| claims.get("exp").and_then(Value::as_u64))
        .is_none_or(|exp| exp <= now + margin.as_secs())
}

/// Fails with `MalformedToken` when the token, its header, its `alg` or its signature cannot be read,
/// and with `InvalidSignature` when `alg` is not `HS256` or the HMAC does not match.
#[cfg(feature = "hmac")]
pub fn verify_signature(token: &str, secret: &str) -> Result<(), SignatureError> {
    let [header_segment, payload_segment, signature_segment] =
        split_compact(token).ok_or(SignatureError::MalformedToken)?;
    let header = decode_json_object(header_segment).ok_or(SignatureError::MalformedToken)?;
    let alg = header
        .get("alg")
        .and_then(Value::as_str)
        .ok_or(SignatureError::MalformedToken)?;
    if alg != "HS256" {
        return Err(SignatureError::InvalidSignature);
    }
    let signature = URL_SAFE_NO_PAD
        .decode(signature_segment)
        .map_err(|_| SignatureError::MalformedToken)?;
    let signing_input = &token[..header_segment.len() + 1 + payload_segment.len()];
    hmac::verify(&hmac_key(secret), signing_input.as_bytes(), &signature)
        .map_err(|_| SignatureError::InvalidSignature)
}

#[cfg(feature = "hmac")]
fn hmac_key(secret: &str) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes())
}

fn split_compact(token: &str) -> Option<[&str; 3]> {
    token.split('.').collect::<Vec<_>>().try_into().ok()
}

fn decode_json_object(segment: &str) -> Option<Map<String, Value>> {
    let bytes = URL_SAFE_NO_PAD.decode(segment).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_token_expires_within_the_margin_only_once_exp_is_that_close() {
        // Arrange
        let margin = Duration::from_secs(300);
        let token = sign_token(&json!({ "appId": "APP", "exp": 1_000 }), "s").unwrap();

        // Act / Assert
        assert!(!expires_within(&token, margin, 600));
        assert!(expires_within(&token, margin, 700));
        assert!(expires_within("not-a-jwt", margin, 0));
    }

    #[test]
    fn signed_token_verifies_with_the_same_secret() {
        // Arrange
        let token = sign_token(&json!({ "appId": "APP" }), "secret").unwrap();

        // Act / Assert
        assert_eq!(verify_signature(&token, "secret"), Ok(()));
    }

    #[test]
    fn decoded_unverified_payload_is_the_signed_payload() {
        // Arrange
        let token = sign_token(&json!({ "appId": "APP", "iat": 1 }), "secret").unwrap();

        // Act
        let payload = decode_unverified_payload(&token).unwrap();

        // Assert
        assert_eq!(Value::Object(payload), json!({ "appId": "APP", "iat": 1 }));
    }

    #[test]
    fn decoded_unverified_claims_need_an_app_id() {
        // Arrange
        let token = sign_token(&json!({ "appId": "APP", "exp": 2 }), "secret").unwrap();
        let without_app_id = sign_token(&json!({ "exp": 2 }), "secret").unwrap();

        // Act
        let claims = decode_unverified_claims(&token);

        // Assert
        assert_eq!(
            claims.map(|claims| (claims.app_id, claims.exp)),
            Some(("APP".to_string(), Some(2)))
        );
        assert_eq!(decode_unverified_claims(&without_app_id), None);
        assert_eq!(decode_unverified_claims("not-a-jwt"), None);
    }

    #[test]
    fn token_signed_with_another_secret_is_invalid() {
        // Arrange
        let token = sign_token(&json!({ "appId": "APP" }), "secret").unwrap();

        // Act / Assert
        assert_eq!(
            verify_signature(&token, "other"),
            Err(SignatureError::InvalidSignature)
        );
    }

    #[test]
    fn algorithm_other_than_hs256_is_invalid() {
        // Arrange
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(r#"{"appId":"APP"}"#);
        let token = format!("{header}.{payload}.");

        // Act / Assert
        assert_eq!(
            verify_signature(&token, "secret"),
            Err(SignatureError::InvalidSignature)
        );
    }

    #[test]
    fn token_without_three_segments_is_malformed() {
        // Act / Assert
        assert_eq!(decode_unverified_payload("not-a-jwt"), None);
        assert_eq!(
            verify_signature("a.b", "secret"),
            Err(SignatureError::MalformedToken)
        );
    }

    #[test]
    fn payload_that_is_not_a_json_object_is_malformed() {
        // Arrange
        let token = sign_token(&json!(["APP"]), "secret").unwrap();

        // Act / Assert
        assert_eq!(decode_unverified_payload(&token), None);
    }

    #[test]
    fn signature_that_is_not_base64url_is_malformed() {
        // Arrange
        let token = sign_token(&json!({ "appId": "APP" }), "secret").unwrap();
        let signing_input = token.rsplit_once('.').unwrap().0;
        let tampered = format!("{signing_input}.!!!");

        // Act / Assert
        assert_eq!(
            verify_signature(&tampered, "secret"),
            Err(SignatureError::MalformedToken)
        );
    }
}
