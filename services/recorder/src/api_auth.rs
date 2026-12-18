use auth_token::{Access, AuthorizeError, ClaimPolicy, SignedToken, VtsClient};
use http_server::bearer_token;
use hyper::{HeaderMap, StatusCode};

#[derive(Debug)]
pub(crate) struct AuthError {
    pub(crate) status: StatusCode,
    pub(crate) message: &'static str,
}

impl From<AuthorizeError> for AuthError {
    fn from(error: AuthorizeError) -> Self {
        let (status, message) = error.http_error();
        Self { status, message }
    }
}

pub(crate) async fn authorize(
    headers: &HeaderMap,
    vts: &VtsClient,
    namespace: &str,
) -> Result<(), AuthError> {
    vts.authorize(
        bearer_token(headers),
        Access::Subscribe,
        namespace,
        ClaimPolicy::default(),
    )
    .await
    .map(|_| ())
    .map_err(AuthError::from)
}

pub(crate) async fn authenticate(
    headers: &HeaderMap,
    vts: &VtsClient,
) -> Result<SignedToken, AuthError> {
    vts.authenticate(bearer_token(headers), ClaimPolicy::default())
        .await
        .map_err(AuthError::from)
}

pub(crate) enum Viewer {
    /// `--insecure-skip-auth`.
    Anyone,
    Token(Box<SignedToken>),
}

impl Viewer {
    pub(crate) fn may_view(&self, namespace: &str) -> bool {
        match self {
            Self::Anyone => true,
            Self::Token(token) => token.permits(Access::Subscribe, namespace),
        }
    }
}

#[cfg(test)]
mod tests {
    use auth_token::unix_now;
    use hyper::header::AUTHORIZATION;
    use serde_json::{Value, json};

    use super::*;

    async fn authorize_token(token: Value, namespace: &str) -> Result<(), AuthError> {
        let server = http_server::testing::StubServer::run(StatusCode::OK, token.to_string()).await;
        let vts = VtsClient::new(format!("{}/verify", server.url()));
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer token".parse().unwrap());
        authorize(&headers, &vts, namespace).await
    }

    fn token(is_relay: bool, subscribe: &str, iat: u64, exp: u64) -> Value {
        json!({
            "appId": "APP",
            "isRelay": is_relay,
            "claims": { "appId": "APP", "subscribe": subscribe, "iat": iat, "exp": exp },
        })
    }

    #[tokio::test]
    async fn every_room_requires_a_successful_vts_response() {
        // Arrange
        let server = http_server::testing::StubServer::run(StatusCode::UNAUTHORIZED, "{}").await;
        let vts = VtsClient::new(format!("{}/verify", server.url()));
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unreachable_vts = VtsClient::new(format!(
            "http://{}/verify",
            closed_listener.local_addr().unwrap()
        ));
        drop(closed_listener);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer invalid".parse().unwrap());

        // Act / Assert
        assert_eq!(
            authorize(&HeaderMap::new(), &vts, "anon/room")
                .await
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            authorize(&headers, &vts, "APP/room")
                .await
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            authorize(&headers, &unreachable_vts, "APP/room")
                .await
                .unwrap_err()
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_relay_token_covering_the_namespace_is_forbidden() {
        // Arrange
        let now = unix_now();
        let relay = token(true, "room", now - 10, now + 60);

        // Act
        let error = authorize_token(relay, "APP/room").await.unwrap_err();

        // Assert
        assert_eq!(error.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn scopes_are_checked_on_component_boundaries_and_expired_tokens_fail() {
        // Arrange
        let now = unix_now();

        // Act / Assert
        assert!(
            authorize_token(token(false, "room", now - 10, now + 60), "APP/room")
                .await
                .is_ok()
        );
        assert!(
            authorize_token(
                token(false, "room", now - 10, now + 60),
                "APP/room/recordings/id"
            )
            .await
            .is_ok()
        );
        assert_eq!(
            authorize_token(token(false, "room", now - 10, now + 60), "APP/room2")
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize_token(token(false, "room", now - 10, now + 60), "OTHER/room")
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize_token(token(false, "room", now - 200, now - 120), "APP/room")
                .await
                .unwrap_err()
                .status,
            StatusCode::UNAUTHORIZED
        );
    }
}
