use std::time::Duration;

use moqt::{TokenClaims, TokenClaimsReader};

/// A [`moqt::TokenClaimsReader`] that reads `appId` and `exp` from a token
/// without verifying its signature.
pub fn token_claims_reader() -> TokenClaimsReader {
    TokenClaimsReader::new(read_claims)
}

fn read_claims(token: &str) -> Option<TokenClaims> {
    crate::decode_unverified_claims(token).map(|claims| TokenClaims {
        app_id: claims.app_id,
        expires_at: claims.exp.map(Duration::from_secs),
    })
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    use super::*;

    fn token(payload: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn reads_app_id_and_expiry() {
        // Arrange
        let token = token(&json!({ "appId": "APP", "exp": 1234 }));

        // Act
        let claims = read_claims(&token);

        // Assert
        assert_eq!(
            claims,
            Some(TokenClaims {
                app_id: "APP".into(),
                expires_at: Some(Duration::from_secs(1234)),
            })
        );
    }

    #[test]
    fn token_without_expiry_has_no_expiry() {
        // Arrange
        let token = token(&json!({ "appId": "APP" }));

        // Act
        let claims = read_claims(&token);

        // Assert
        assert_eq!(
            claims,
            Some(TokenClaims {
                app_id: "APP".into(),
                expires_at: None,
            })
        );
    }

    #[test]
    fn token_without_app_id_or_malformed_is_unreadable() {
        // Arrange
        let without_app_id = token(&json!({ "exp": 1234 }));
        let malformed_payload = format!(
            "{}.{}.signature",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#),
            URL_SAFE_NO_PAD.encode(b"not json")
        );

        // Act / Assert
        assert_eq!(read_claims(&without_app_id), None);
        assert_eq!(read_claims(&malformed_payload), None);
        assert_eq!(read_claims("not-a-jwt"), None);
        assert_eq!(read_claims("a.b"), None);
    }
}
