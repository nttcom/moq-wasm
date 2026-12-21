use std::time::Duration;

use auth_token::{Access, AuthorizeError, ClaimPolicy, SignedToken, VtsClient};
use http_server::bearer_token;
use hyper::{HeaderMap, StatusCode};

const LAUNCH_TOKEN_POLICY: ClaimPolicy = ClaimPolicy {
    max_token_ttl: Duration::from_secs(5 * 60),
    clock_leeway: Duration::from_secs(60),
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Rejection {
    pub(crate) status: StatusCode,
    pub(crate) error: &'static str,
}

pub(crate) fn rejected(status: StatusCode, error: &'static str) -> Rejection {
    Rejection { status, error }
}

fn rejection(error: AuthorizeError) -> Rejection {
    let (status, error) = error.http_error();
    rejected(status, error)
}

pub(crate) enum Launcher {
    /// `--insecure-skip-auth`.
    Anyone,
    Token(Box<SignedToken>),
}

impl Launcher {
    pub(crate) fn may_manage(&self, namespace_prefix: &str) -> bool {
        match self {
            Self::Anyone => true,
            Self::Token(token) => token.permits(Access::Bots, namespace_prefix),
        }
    }

    /// Whether the caller may read type metadata, which no room scopes: any
    /// launch token with a `bots` claim may.
    pub(crate) fn may_read_types(&self) -> bool {
        match self {
            Self::Anyone => true,
            Self::Token(token) => !token.is_relay && token.claims.bots.is_some(),
        }
    }
}

pub(crate) enum LaunchAuth {
    Vts(VtsClient),
    Insecure,
}

impl LaunchAuth {
    pub(crate) fn new(vts_url: String) -> Self {
        Self::Vts(VtsClient::new(vts_url))
    }

    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        namespace_prefix: &str,
    ) -> Result<String, Rejection> {
        let Self::Vts(vts) = self else {
            return Ok(namespace_prefix
                .split('/')
                .next()
                .unwrap_or_default()
                .to_string());
        };
        let verified = vts
            .authorize(
                bearer_token(headers),
                Access::Bots,
                namespace_prefix,
                LAUNCH_TOKEN_POLICY,
            )
            .await
            .map_err(rejection)?;
        Ok(verified.app_id)
    }

    pub(crate) async fn authenticate(&self, headers: &HeaderMap) -> Result<Launcher, Rejection> {
        let Self::Vts(vts) = self else {
            return Ok(Launcher::Anyone);
        };
        vts.authenticate(bearer_token(headers), LAUNCH_TOKEN_POLICY)
            .await
            .map(|token| Launcher::Token(Box::new(token)))
            .map_err(rejection)
    }

    pub(crate) async fn authorize_types(&self, headers: &HeaderMap) -> Result<(), Rejection> {
        if self.authenticate(headers).await?.may_read_types() {
            Ok(())
        } else {
            Err(rejected(StatusCode::FORBIDDEN, "forbidden"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_authorization_the_app_is_the_rooms_first_element() {
        // Act
        let app_id = LaunchAuth::Insecure
            .authorize(&HeaderMap::new(), "anon/room")
            .await;

        // Assert
        assert_eq!(app_id, Ok("anon".to_string()));
    }
}
