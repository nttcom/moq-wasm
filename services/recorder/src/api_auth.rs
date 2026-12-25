use auth_token::{Access, AuthorizeError, ClaimPolicy, SignedToken, VtsClient};
use http_server::bearer_token;
use hyper::HeaderMap;

use crate::ServeArgs;

/// The client of `--auth-vts-url`, or `None` with `--insecure-skip-auth`.
pub(crate) fn vts_client(args: &ServeArgs) -> Option<VtsClient> {
    (!args.insecure_skip_auth).then(|| {
        // clap requires `--auth-vts-url` unless `--insecure-skip-auth`.
        let url = args
            .auth_vts_url
            .clone()
            .expect("--auth-vts-url without --insecure-skip-auth");
        VtsClient::new(url)
    })
}

/// Who the request's token is, checked against `vts` when there is one.
pub(crate) async fn viewer(
    headers: &HeaderMap,
    vts: Option<&VtsClient>,
) -> Result<Viewer, AuthorizeError> {
    let Some(vts) = vts else {
        return Ok(Viewer::Anyone);
    };
    authenticate(headers, vts)
        .await
        .map(|token| Viewer::Token(Box::new(token)))
}

pub(crate) async fn authorize(
    headers: &HeaderMap,
    vts: &VtsClient,
    namespace: &str,
) -> Result<(), AuthorizeError> {
    vts.authorize(
        bearer_token(headers),
        Access::Subscribe,
        namespace,
        ClaimPolicy::default(),
    )
    .await
    .map(|_| ())
}

async fn authenticate(headers: &HeaderMap, vts: &VtsClient) -> Result<SignedToken, AuthorizeError> {
    vts.authenticate(bearer_token(headers), ClaimPolicy::default())
        .await
}

#[derive(Debug, Clone)]
pub(crate) enum Viewer {
    /// `--insecure-skip-auth`.
    Anyone,
    Token(Box<SignedToken>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SearchScope {
    /// `--insecure-skip-auth`.
    Everything,
    /// A token whose `subscribe` claim covers this namespace prefix.
    Prefix(String),
    /// A token without the claim, or a relay token.
    Nothing,
}

impl Viewer {
    pub(crate) fn may_view(&self, namespace: &str) -> bool {
        match self {
            Self::Anyone => true,
            Self::Token(token) => token.permits(Access::Subscribe, namespace),
        }
    }

    pub(crate) fn search_scope(&self) -> SearchScope {
        match self {
            Self::Anyone => SearchScope::Everything,
            Self::Token(token) => match token.permitted_prefix(Access::Subscribe) {
                Some(prefix) => SearchScope::Prefix(prefix),
                None => SearchScope::Nothing,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use auth_token::{Claims, unix_now};
    use hyper::{StatusCode, header::AUTHORIZATION};
    use serde_json::{Value, json};

    use super::*;

    async fn authorize_token(token: Value, namespace: &str) -> Result<(), AuthorizeError> {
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

    fn viewer(is_relay: bool, subscribe: Option<&str>) -> Viewer {
        Viewer::Token(Box::new(SignedToken {
            app_id: "APP".to_string(),
            is_relay,
            claims: Claims {
                app_id: "APP".to_string(),
                publish: None,
                subscribe: subscribe.map(str::to_string),
                bots: None,
                calls: None,
                iat: None,
                exp: None,
                relay_id: None,
            },
        }))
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
                .http_error()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            authorize(&headers, &vts, "APP/room")
                .await
                .unwrap_err()
                .http_error()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            authorize(&headers, &unreachable_vts, "APP/room")
                .await
                .unwrap_err()
                .http_error()
                .0,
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
        assert_eq!(error.http_error().0, StatusCode::FORBIDDEN);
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
                .http_error()
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize_token(token(false, "room", now - 10, now + 60), "OTHER/room")
                .await
                .unwrap_err()
                .http_error()
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            authorize_token(token(false, "room", now - 200, now - 120), "APP/room")
                .await
                .unwrap_err()
                .http_error()
                .0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn search_scope_is_everything_anyone_the_claim_prefix_or_nothing() {
        // Act / Assert
        assert_eq!(Viewer::Anyone.search_scope(), SearchScope::Everything);
        assert_eq!(
            viewer(false, Some("room")).search_scope(),
            SearchScope::Prefix("APP/room".to_string())
        );
        assert_eq!(
            viewer(false, Some("")).search_scope(),
            SearchScope::Prefix("APP".to_string())
        );
        assert_eq!(viewer(false, None).search_scope(), SearchScope::Nothing);
        assert_eq!(
            viewer(true, Some("room")).search_scope(),
            SearchScope::Nothing
        );
    }
}
