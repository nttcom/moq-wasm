use auth_token::{
    ANONYMOUS_APP_ID, Access, AuthorizeError, Rejection, SignedToken, VtsVerifyError,
};
use http_server::bearer_token;
use hyper::{HeaderMap, header::AUTHORIZATION};

use crate::app_verifier::AppVerifier;

async fn verified_token(
    headers: &HeaderMap,
    verifier: Option<&AppVerifier>,
) -> Result<Option<SignedToken>, Rejection> {
    if !headers.contains_key(AUTHORIZATION) {
        return Ok(None);
    }
    let token = bearer_token(headers).ok_or(AuthorizeError::MissingToken)?;
    let verifier = verifier.ok_or_else(|| {
        AuthorizeError::Verify(VtsVerifyError::Unavailable(anyhow::anyhow!(
            "no VTS is configured"
        )))
    })?;
    Ok(Some(verifier.verify(token).await?))
}

pub(crate) async fn viewer_app(
    headers: &HeaderMap,
    verifier: Option<&AppVerifier>,
) -> Result<String, Rejection> {
    let Some(signed) = verified_token(headers, verifier).await? else {
        return Ok(ANONYMOUS_APP_ID.to_string());
    };
    if !signed.covers(Access::Subscribe, &signed.app_id) {
        return Err(AuthorizeError::Forbidden.into());
    }
    Ok(signed.app_id)
}

pub(crate) async fn viewer_demos(
    headers: &HeaderMap,
    verifier: Option<&AppVerifier>,
) -> Result<(), Rejection> {
    let Some(signed) = verified_token(headers, verifier).await? else {
        return Err(AuthorizeError::MissingToken.into());
    };
    if !signed.is_relay {
        return Err(AuthorizeError::Forbidden.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use auth_token::Rejection;
    use http_server::testing::StubServer;
    use hyper::{HeaderMap, StatusCode, header::AUTHORIZATION};

    use super::{viewer_app, viewer_demos};
    use crate::{
        app_verifier::AppVerifier,
        test_support::{vts_answer, vts_relay_answer},
    };

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        headers
    }

    async fn verifier_answering(status: StatusCode, body: String) -> (AppVerifier, StubServer) {
        let vts = StubServer::run(status, body).await;
        (AppVerifier::new(format!("{}/verify", vts.url())), vts)
    }

    const MISSING_TOKEN: Rejection = Rejection {
        status: StatusCode::UNAUTHORIZED,
        error: "unauthorized",
    };
    const FORBIDDEN: Rejection = Rejection {
        status: StatusCode::FORBIDDEN,
        error: "forbidden",
    };
    const VTS_UNAVAILABLE: Rejection = Rejection {
        status: StatusCode::SERVICE_UNAVAILABLE,
        error: "vts_unavailable",
    };

    #[tokio::test]
    async fn a_request_without_a_token_reads_the_anonymous_app() {
        // Act / Assert
        assert_eq!(
            viewer_app(&HeaderMap::new(), None).await,
            Ok("anon".to_string())
        );
    }

    #[tokio::test]
    async fn a_token_covering_its_whole_app_reads_that_app() {
        // Arrange
        let (verifier, _vts) =
            verifier_answering(StatusCode::OK, vts_answer("app-1", Some(""))).await;

        // Act / Assert
        assert_eq!(
            viewer_app(&bearer("jwt"), Some(&verifier)).await,
            Ok("app-1".to_string())
        );
    }

    #[tokio::test]
    async fn a_token_for_part_of_its_app_or_for_publishing_only_is_forbidden() {
        // Arrange
        let (room, _room_vts) =
            verifier_answering(StatusCode::OK, vts_answer("app-1", Some("room"))).await;
        let (publisher, _publisher_vts) =
            verifier_answering(StatusCode::OK, vts_answer("app-1", None)).await;

        // Act / Assert
        assert_eq!(
            viewer_app(&bearer("jwt"), Some(&room)).await,
            Err(FORBIDDEN)
        );
        assert_eq!(
            viewer_app(&bearer("jwt"), Some(&publisher)).await,
            Err(FORBIDDEN)
        );
    }

    #[tokio::test]
    async fn a_rejected_or_malformed_token_is_unauthorized() {
        // Arrange
        let (verifier, _vts) =
            verifier_answering(StatusCode::UNAUTHORIZED, r#"{"error":"bad"}"#.to_string()).await;
        let mut basic = HeaderMap::new();
        basic.insert(AUTHORIZATION, "Basic abc".parse().unwrap());

        // Act / Assert
        assert_eq!(
            viewer_app(&bearer("jwt"), Some(&verifier)).await,
            Err(Rejection {
                status: StatusCode::UNAUTHORIZED,
                error: "invalid_token",
            })
        );
        assert_eq!(
            viewer_app(&basic, Some(&verifier)).await,
            Err(MISSING_TOKEN)
        );
    }

    #[tokio::test]
    async fn a_token_without_a_vts_cannot_be_verified() {
        // Act / Assert
        assert_eq!(viewer_app(&bearer("jwt"), None).await, Err(VTS_UNAVAILABLE));
    }

    #[tokio::test]
    async fn the_demo_usage_needs_a_relay_token() {
        // Arrange
        let (client, _client_vts) =
            verifier_answering(StatusCode::OK, vts_answer("app-1", Some(""))).await;
        let (relay, _relay_vts) =
            verifier_answering(StatusCode::OK, vts_relay_answer("relay")).await;

        // Act / Assert
        assert_eq!(
            viewer_demos(&HeaderMap::new(), None).await,
            Err(MISSING_TOKEN)
        );
        assert_eq!(
            viewer_demos(&bearer("jwt"), Some(&client)).await,
            Err(FORBIDDEN)
        );
        assert_eq!(viewer_demos(&bearer("jwt"), Some(&relay)).await, Ok(()));
    }

    #[tokio::test]
    async fn the_demo_usage_rejects_a_token_without_a_vts() {
        // Act / Assert
        assert_eq!(
            viewer_demos(&bearer("jwt"), None).await,
            Err(VTS_UNAVAILABLE)
        );
    }
}
