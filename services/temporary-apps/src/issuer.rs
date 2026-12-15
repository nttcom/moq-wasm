use std::time::Duration;

use anyhow::Context;
use auth_token::{
    Claims, TEMPORARY_APP_ID_PREFIX, decode_unverified_claims, sign_token, verify_signature,
};
use serde::Serialize;

pub(crate) const TOKEN_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// A launch token is signed for one call to `bot-dispatcher`.
const LAUNCH_TOKEN_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(crate) enum RefreshError {
    /// Not a temporary app token signed with this issuer's secret.
    NotIssuedHere,
    Expired,
    Internal(anyhow::Error),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IssuedToken {
    pub(crate) token: String,
    pub(crate) app_id: String,
    /// Unix seconds.
    pub(crate) expires_at: u64,
}

/// Signs the tokens of temporary apps with the secret the VTS verifies them with.
pub struct TemporaryApps {
    secret: String,
}

impl TemporaryApps {
    pub fn new(secret: String) -> Self {
        Self { secret }
    }

    /// A token for a new temporary app, allowed to publish and subscribe
    /// anywhere under the app's root. `now` is Unix seconds.
    pub(crate) fn issue(&self, now: u64) -> anyhow::Result<IssuedToken> {
        let claims = Claims::issued(
            random_app_id()?,
            Some(String::new()),
            Some(String::new()),
            now,
            TOKEN_LIFETIME,
        );
        self.sign(claims, now)
    }

    /// Another hour for `token`, which keeps its app and every scope claim,
    /// unless it has a `bots` claim.
    pub(crate) fn refresh(&self, token: &str, now: u64) -> Result<IssuedToken, RefreshError> {
        let claims = self.verify(token, now)?;
        if claims.bots.is_some() {
            return Err(RefreshError::NotIssuedHere);
        }
        self.sign(claims, now).map_err(RefreshError::Internal)
    }

    /// The verified claims of a temporary app token this issuer signed that
    /// has not expired. `now` is Unix seconds.
    pub(crate) fn verify(&self, token: &str, now: u64) -> Result<Claims, RefreshError> {
        verify_signature(token, &self.secret).map_err(|_| RefreshError::NotIssuedHere)?;
        let claims = decode_unverified_claims(token).ok_or(RefreshError::NotIssuedHere)?;
        if !claims.app_id.starts_with(TEMPORARY_APP_ID_PREFIX) {
            return Err(RefreshError::NotIssuedHere);
        }
        if claims.exp.is_none_or(|exp| exp <= now) {
            return Err(RefreshError::Expired);
        }
        Ok(claims)
    }

    /// The launch token `bot-dispatcher` takes from an app server
    /// (docs/architecture/bot-dispatcher/architecture.md): it may start, stop and read
    /// bots anywhere under the app's root and grants nothing on the relay.
    pub(crate) fn sign_launch(&self, app_id: &str, now: u64) -> anyhow::Result<String> {
        let claims = Claims {
            bots: Some(String::new()),
            ..Claims::issued(app_id.to_owned(), None, None, now, LAUNCH_TOKEN_LIFETIME)
        };
        sign_token(&claims, &self.secret)
    }

    /// Signs `claims` with `iat` = `now` and `exp` an hour later.
    fn sign(&self, claims: Claims, now: u64) -> anyhow::Result<IssuedToken> {
        let expires_at = now + TOKEN_LIFETIME.as_secs();
        let claims = Claims {
            iat: Some(now),
            exp: Some(expires_at),
            ..claims
        };
        Ok(IssuedToken {
            token: sign_token(&claims, &self.secret)?,
            app_id: claims.app_id,
            expires_at,
        })
    }
}

fn random_app_id() -> anyhow::Result<String> {
    let mut bytes = [0; 16];
    aws_lc_rs::rand::fill(&mut bytes)
        .ok()
        .context("the system random generator failed")?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{TEMPORARY_APP_ID_PREFIX}{hex}"))
}

#[cfg(test)]
mod tests {
    use auth_token::{decode_unverified_payload, sign_token};
    use serde_json::json;

    use super::*;

    const SECRET: &str = "temporary-secret";
    const NOW: u64 = 1_759_600_000;

    fn issuer() -> TemporaryApps {
        TemporaryApps::new(SECRET.into())
    }

    fn claims_of(token: &str) -> serde_json::Value {
        serde_json::Value::Object(decode_unverified_payload(token).unwrap())
    }

    #[test]
    fn a_launch_token_covers_the_apps_bots_and_nothing_on_the_relay() {
        // Act
        let token = issuer().sign_launch("temp-1", NOW).unwrap();

        // Assert
        verify_signature(&token, SECRET).unwrap();
        assert_eq!(
            claims_of(&token),
            json!({ "appId": "temp-1", "bots": "", "iat": NOW, "exp": NOW + 60 })
        );
    }

    #[test]
    fn issue_signs_a_one_hour_token_for_the_whole_root_of_a_new_temporary_app() {
        // Act
        let issued = issuer().issue(NOW).unwrap();

        // Assert
        verify_signature(&issued.token, SECRET).unwrap();
        assert!(issued.app_id.starts_with(TEMPORARY_APP_ID_PREFIX));
        assert_eq!(issued.expires_at, NOW + 3600);
        assert_eq!(
            claims_of(&issued.token),
            json!({
                "appId": issued.app_id,
                "publish": "",
                "subscribe": "",
                "iat": NOW,
                "exp": NOW + 3600,
            })
        );
    }

    #[test]
    fn issue_gives_every_token_another_app() {
        // Arrange
        let issuer = issuer();

        // Act
        let (first, second) = (issuer.issue(NOW).unwrap(), issuer.issue(NOW).unwrap());

        // Assert
        assert_ne!(first.app_id, second.app_id);
    }

    #[test]
    fn refresh_keeps_the_app_and_restarts_the_hour() {
        // Arrange
        let issuer = issuer();
        let issued = issuer.issue(NOW).unwrap();

        // Act
        let refreshed = issuer.refresh(&issued.token, NOW + 3000).unwrap();

        // Assert
        assert_eq!(refreshed.app_id, issued.app_id);
        assert_eq!(refreshed.expires_at, NOW + 3000 + 3600);
    }

    #[test]
    fn refresh_keeps_the_scope_of_a_room_scoped_token() {
        // Arrange
        let token = sign_token(
            &json!({ "appId": "temp-1", "publish": "room/bots/recorder", "subscribe": "room", "iat": NOW, "exp": NOW + 3600 }),
            SECRET,
        )
        .unwrap();

        // Act
        let refreshed = issuer().refresh(&token, NOW + 3000).unwrap();

        // Assert
        assert_eq!(
            claims_of(&refreshed.token),
            json!({
                "appId": "temp-1",
                "publish": "room/bots/recorder",
                "subscribe": "room",
                "iat": NOW + 3000,
                "exp": NOW + 3000 + 3600,
            })
        );
    }

    #[test]
    fn refresh_rejects_a_launch_token() {
        // Arrange
        let issuer = issuer();
        let token = issuer.sign_launch("temp-1", NOW).unwrap();

        // Act / Assert
        assert!(matches!(
            issuer.refresh(&token, NOW + 30),
            Err(RefreshError::NotIssuedHere)
        ));
    }

    #[test]
    fn refresh_rejects_any_token_with_a_bots_claim() {
        // Arrange
        let token = sign_token(
            &json!({ "appId": "temp-1", "publish": "", "subscribe": "", "bots": "room", "iat": NOW, "exp": NOW + 60 }),
            SECRET,
        )
        .unwrap();

        // Act / Assert
        assert!(matches!(
            issuer().refresh(&token, NOW),
            Err(RefreshError::NotIssuedHere)
        ));
    }

    #[test]
    fn refresh_rejects_an_expired_token() {
        // Arrange
        let issuer = issuer();
        let issued = issuer.issue(NOW).unwrap();

        // Act / Assert
        assert!(matches!(
            issuer.refresh(&issued.token, NOW + 3600),
            Err(RefreshError::Expired)
        ));
    }

    #[test]
    fn refresh_rejects_a_token_signed_with_another_secret() {
        // Arrange
        let token = sign_token(
            &json!({ "appId": "temp-x", "publish": "", "subscribe": "", "iat": NOW, "exp": NOW + 60 }),
            "another-secret",
        )
        .unwrap();

        // Act / Assert
        assert!(matches!(
            issuer().refresh(&token, NOW),
            Err(RefreshError::NotIssuedHere)
        ));
    }

    #[test]
    fn refresh_rejects_an_app_that_is_not_temporary() {
        // Arrange
        let token = sign_token(
            &json!({ "appId": "registered", "publish": "", "subscribe": "", "iat": NOW, "exp": NOW + 60 }),
            SECRET,
        )
        .unwrap();

        // Act / Assert
        assert!(matches!(
            issuer().refresh(&token, NOW),
            Err(RefreshError::NotIssuedHere)
        ));
    }
}
