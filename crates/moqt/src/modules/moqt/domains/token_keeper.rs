use std::{fmt, future::Future, sync::Arc, time::Duration};

use anyhow::anyhow;
use tokio::sync::watch;

use crate::{
    Session,
    modules::{
        executor::{self, AbortOnDrop, BoxFuture, MaybeSend, MaybeSync},
        moqt::domains::token_claims::{TokenClaims, TokenClaimsReader},
    },
};

const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const MIN_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(not(target_arch = "wasm32"))]
type RefreshFn = dyn Fn(String) -> BoxFuture<anyhow::Result<String>> + Send + Sync;
#[cfg(target_arch = "wasm32")]
type RefreshFn = dyn Fn(String) -> BoxFuture<anyhow::Result<String>>;

/// Gets a later token of the same app, given the current one, typically from
/// the application's app server.
#[derive(Clone)]
pub struct RefreshToken(Arc<RefreshFn>);

impl RefreshToken {
    pub fn new<F, Fut>(refresh: F) -> Self
    where
        F: Fn(String) -> Fut + MaybeSend + MaybeSync + 'static,
        Fut: Future<Output = anyhow::Result<String>> + MaybeSend + 'static,
    {
        Self(Arc::new(
            move |token| -> BoxFuture<anyhow::Result<String>> { Box::pin(refresh(token)) },
        ))
    }
}

impl fmt::Debug for RefreshToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RefreshToken")
    }
}

/// Keeps a client session's token fresh until dropped. Each refresh calls
/// `RefreshToken` with the current token and hands what it returns to
/// `Session::refresh_token`, `REFRESH_MARGIN` before the token expires or
/// halfway through a shorter lifetime. A refresh fails when `RefreshToken`
/// fails, returns a token of another app or one that does not expire later,
/// when the relay refuses the new token, or when all that takes longer than
/// `REFRESH_TIMEOUT` or the token has left. A failed refresh is tried again
/// with the same token until the token expires.
pub struct TokenKeeper {
    expired: watch::Receiver<bool>,
    _task: AbortOnDrop,
}

impl TokenKeeper {
    /// Fails, starting nothing, when `session` was connected without a token,
    /// or when `read_claims` cannot read its token's claims.
    pub fn run(
        session: Arc<Session>,
        refresh: RefreshToken,
        read_claims: TokenClaimsReader,
    ) -> anyhow::Result<Self> {
        let token = session.current_token()?;
        let claims = read_claims.read(&token)?;
        let (expired_sender, expired) = watch::channel(false);
        let task = executor::spawn("moqt-token-keeper", async move {
            if keep_fresh(&session, &refresh, &read_claims, token, claims)
                .await
                .is_err()
            {
                expired_sender.send_replace(true);
            }
        })
        .abort_on_drop();
        Ok(Self {
            expired,
            _task: task,
        })
    }

    /// Resolves once the token expired while its refreshes kept failing; the
    /// keeper has stopped then. Stays pending for a token that does not
    /// expire.
    pub async fn expired(&self) {
        let mut expired = self.expired.clone();
        if expired.wait_for(|expired| *expired).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

struct TokenExpired;

async fn keep_fresh(
    session: &Session,
    refresh: &RefreshToken,
    read_claims: &TokenClaimsReader,
    mut token: String,
    mut claims: TokenClaims,
) -> Result<(), TokenExpired> {
    while let Some(expires_at) = claims.expires_at {
        let now = executor::system_time();
        executor::sleep(refresh_at(expires_at, now).saturating_sub(now)).await;
        (token, claims) = renew(session, refresh, read_claims, &token, &claims, expires_at).await?;
    }
    Ok(())
}

async fn renew(
    session: &Session,
    refresh: &RefreshToken,
    read_claims: &TokenClaimsReader,
    token: &str,
    claims: &TokenClaims,
    expires_at: Duration,
) -> Result<(String, TokenClaims), TokenExpired> {
    let app_id = claims.app_id.as_str();
    loop {
        let left = expires_at.saturating_sub(executor::system_time());
        if left.is_zero() {
            tracing::error!(app_id, "the token expired");
            return Err(TokenExpired);
        }
        let attempt = async {
            let next = (refresh.0)(token.to_string()).await?;
            let next_claims = claims.later(read_claims.read(&next)?)?;
            session
                .refresh_token_for(next.clone(), next_claims.app_id.clone())
                .await?;
            anyhow::Ok((next, next_claims))
        };
        let error = match executor::timeout(REFRESH_TIMEOUT.min(left), attempt).await {
            Ok(Ok((next, next_claims))) => {
                let expires_at = next_claims
                    .expires_at
                    .map(|expires_at| expires_at.as_secs());
                tracing::info!(app_id, expires_at, "token refreshed");
                return Ok((next, next_claims));
            }
            Ok(Err(error)) => error,
            Err(()) => anyhow!("the refresh did not finish within its deadline"),
        };
        let left = expires_at.saturating_sub(executor::system_time());
        if left.is_zero() {
            tracing::error!(error = %format!("{error:#}"), app_id, "the token expired");
            return Err(TokenExpired);
        }
        tracing::warn!(error = %format!("{error:#}"), app_id, "cannot refresh the token yet");
        executor::sleep(retry_delay(left)).await;
    }
}

fn refresh_at(expires_at: Duration, now: Duration) -> Duration {
    let lifetime = expires_at.saturating_sub(now);
    expires_at - REFRESH_MARGIN.min(lifetime / 2)
}

fn retry_delay(left: Duration) -> Duration {
    (left / 2)
        .min(RETRY_INTERVAL)
        .max(MIN_RETRY_INTERVAL)
        .min(left)
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        AuthorizationToken, AuthorizationTokenSource, ClientConfig, RequestErrorCode, SessionEvent,
        TrackProperties,
        modules::test_support::{
            connect_sessions_from, insecure_client_config, native_client_with_config,
            spawn_native_server, within,
        },
        object::ContentExists,
    };

    const REFUSED: &str = "refused";
    const HEADER: &str = "eyJhbGciOiJIUzI1NiJ9";

    fn unix_now() -> u64 {
        executor::system_time().as_secs()
    }

    fn token(app_id: &str, expires_in: Option<u64>, name: &str) -> String {
        let mut claims = json!({ "appId": app_id, "name": name });
        if let Some(expires_in) = expires_in {
            claims["exp"] = json!(unix_now() + expires_in);
        }
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("{HEADER}.{payload}.signature")
    }

    fn token_payload(token: &str) -> Option<serde_json::Value> {
        let payload = token.split('.').nth(1)?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
    }

    fn read_claims(token: &str) -> Option<TokenClaims> {
        let claims = token_payload(token)?;
        let app_id = claims.get("appId")?.as_str()?.to_string();
        let expires_at = match claims.get("exp") {
            None | Some(serde_json::Value::Null) => None,
            Some(expires_at) => Some(Duration::from_secs(expires_at.as_u64()?)),
        };
        Some(TokenClaims { app_id, expires_at })
    }

    fn claims_reader() -> TokenClaimsReader {
        TokenClaimsReader::new(read_claims)
    }

    fn name_of(token: &str) -> String {
        token_payload(token)
            .and_then(|claims| claims.get("name")?.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    async fn session_with(
        name: &str,
        token: Option<AuthorizationTokenSource>,
    ) -> (Arc<Session>, mpsc::UnboundedReceiver<(String, String)>) {
        let (port, accept) = spawn_native_server(name);
        let client = native_client_with_config(ClientConfig {
            authorization_token: token,
            ..insecure_client_config()
        });
        let (client, server) =
            connect_sessions_from(&client, &format!("moqt://127.0.0.1:{port}"), accept)
                .await
                .unwrap();
        (Arc::new(client), answer_refreshes(server))
    }

    fn answer_refreshes(server: Session) -> mpsc::UnboundedReceiver<(String, String)> {
        let (refresh_sender, refresh_receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(event) = server.receive_event().await {
                let SessionEvent::TrackStatus(handler) = event else {
                    continue;
                };
                let token = match handler.authorization_tokens() {
                    [AuthorizationToken::UseValue { token_value, .. }] => {
                        String::from_utf8_lossy(token_value).into_owned()
                    }
                    _ => String::new(),
                };
                if name_of(&token) == REFUSED {
                    let _ = handler
                        .error(RequestErrorCode::Unauthorized, "refused".to_string())
                        .await;
                } else {
                    let _ = handler
                        .ok(
                            Duration::ZERO,
                            ContentExists::False,
                            TrackProperties::default(),
                        )
                        .await;
                }
                let namespace = format!("{}/{}", handler.track_namespace(), handler.track_name());
                let _ = refresh_sender.send((namespace, name_of(&token)));
            }
        });
        refresh_receiver
    }

    fn returning(tokens: Vec<String>) -> RefreshToken {
        let tokens = Arc::new(std::sync::Mutex::new(tokens));
        RefreshToken::new(move |_| {
            let tokens = tokens.clone();
            async move {
                let mut tokens = tokens.lock().unwrap();
                anyhow::ensure!(!tokens.is_empty(), "no token left");
                Ok(tokens.remove(0))
            }
        })
    }

    #[tokio::test]
    async fn refreshing_reads_the_app_id_with_the_given_claims_reader() {
        // Arrange
        let (session, mut refreshes) =
            session_with("refresh-token-reader", Some("opaque".to_string().into())).await;
        let reader = TokenClaimsReader::new(|token| {
            (token == "opaque").then(|| TokenClaims {
                app_id: "app".to_string(),
                expires_at: None,
            })
        });

        // Act
        let refreshed = within(session.refresh_token("opaque".to_string(), reader)).await;

        // Assert
        refreshed.unwrap();
        assert_eq!(
            within(refreshes.recv())
                .await
                .map(|(namespace, _)| namespace),
            Some("app/update_auth_token".to_string())
        );
    }

    #[tokio::test]
    async fn the_keeper_reads_token_claims_with_the_given_reader() {
        // Arrange
        let (session, mut refreshes) =
            session_with("keeper-reader-claims", Some("app:first".to_string().into())).await;
        let reader = TokenClaimsReader::new(|token| {
            let (app_id, name) = token.split_once(':')?;
            let expires_at =
                (name == "first").then(|| executor::system_time() + Duration::from_secs(2));
            Some(TokenClaims {
                app_id: app_id.to_string(),
                expires_at,
            })
        });
        let refresh = returning(vec!["app:renewed".to_string()]);

        // Act
        let _keeper = TokenKeeper::run(session, refresh, reader).unwrap();
        let refreshed = within(refreshes.recv()).await;

        // Assert
        assert_eq!(
            refreshed.map(|(namespace, _)| namespace).as_deref(),
            Some("app/update_auth_token")
        );
    }

    #[tokio::test]
    async fn a_refreshed_token_goes_to_the_relay_on_its_app_s_namespace_and_to_later_connections() {
        // Arrange
        let first = token("app", None, "first");
        let (session, mut refreshes) = session_with("refresh-token-sent", Some(first.into())).await;
        let renewed = token("app", None, "renewed");

        // Act
        let refreshed = within(session.refresh_token(renewed.clone(), claims_reader())).await;

        // Assert
        refreshed.unwrap();
        assert_eq!(
            within(refreshes.recv()).await,
            Some(("app/update_auth_token".to_string(), "renewed".to_string()))
        );
        assert_eq!(session.current_token().unwrap(), renewed);
    }

    #[tokio::test]
    async fn a_token_the_relay_refuses_fails_and_is_still_presented_on_later_connections() {
        // Arrange
        let first = token("app", None, "first");
        let (session, _refreshes) = session_with("refresh-token-refused", Some(first.into())).await;
        let refused = token("app", None, REFUSED);

        // Act
        let refreshed = within(session.refresh_token(refused.clone(), claims_reader())).await;

        // Assert
        assert!(refreshed.is_err());
        assert_eq!(session.current_token().unwrap(), refused);
    }

    #[tokio::test]
    async fn refreshing_fails_without_sending_for_an_opaque_token_or_no_token() {
        // Arrange
        let first = token("app", None, "first");
        let (with_token, mut refreshes) =
            session_with("refresh-token-opaque", Some(first.into())).await;
        let (without_token, _) = session_with("refresh-token-none", None).await;
        let renewed = token("app", None, "renewed");

        // Act
        let opaque = with_token
            .refresh_token("opaque".to_string(), claims_reader())
            .await;
        let tokenless = without_token.refresh_token(renewed, claims_reader()).await;

        // Assert
        assert!(opaque.is_err() && tokenless.is_err());
        assert!(refreshes.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_refreshed_token_goes_to_the_relay_for_a_provider_session() {
        // Arrange
        let first = token("app", None, "first");
        let provider = AuthorizationTokenSource::provider({
            let first = first.clone();
            move || {
                let first = first.clone();
                async move { Ok(first) }
            }
        });
        let (session, mut refreshes) = session_with("refresh-token-provider", Some(provider)).await;
        let current = session.current_token().unwrap();
        let renewed = token("app", None, "renewed");

        // Act
        let refreshed = within(session.refresh_token(renewed.clone(), claims_reader())).await;

        // Assert
        refreshed.unwrap();
        assert_eq!(current, first);
        assert_eq!(
            within(refreshes.recv()).await,
            Some(("app/update_auth_token".to_string(), "renewed".to_string()))
        );
        assert_eq!(session.current_token().unwrap(), renewed);
    }

    #[tokio::test]
    async fn a_refused_token_still_counts_as_new_from_the_provider_that_returns_it() {
        // Arrange: the provider returns the first token, then a later one it keeps returning
        let first = token("app", None, "first");
        let refused = token("app", None, REFUSED);
        let provided = Arc::new(std::sync::Mutex::new(first.clone()));
        let provider = AuthorizationTokenSource::provider({
            let provided = provided.clone();
            move || {
                let token = provided.lock().unwrap().clone();
                async move { Ok(token) }
            }
        });
        let (session, _refreshes) =
            session_with("refresh-token-provider-refused", Some(provider.clone())).await;
        *provided.lock().unwrap() = refused.clone();

        // Act
        let refreshed = within(session.refresh_token(refused, claims_reader())).await;

        // Assert: an expiry reconnects with it, as it was never in force
        assert!(refreshed.is_err());
        assert_eq!(session.current_token().unwrap(), first);
        assert!(provider.yields_new_token().await);
    }

    #[tokio::test]
    async fn the_keeper_refreshes_a_session_whose_token_comes_from_a_provider() {
        // Arrange
        let first = token("app", Some(2), "first");
        let provider = AuthorizationTokenSource::provider({
            let first = first.clone();
            move || {
                let first = first.clone();
                async move { Ok(first) }
            }
        });
        let (session, mut refreshes) =
            session_with("keeper-provider-refreshes", Some(provider)).await;
        let asked_with = Arc::new(std::sync::Mutex::new(Vec::new()));
        let refresh = RefreshToken::new({
            let asked_with = asked_with.clone();
            move |current| {
                asked_with.lock().unwrap().push(current);
                let renewed = token("app", None, "renewed");
                async move { Ok(renewed) }
            }
        });

        // Act
        let keeper = TokenKeeper::run(session, refresh, claims_reader()).unwrap();
        let refreshed = within(refreshes.recv()).await;

        // Assert
        assert_eq!(refreshed.map(|(_, name)| name).as_deref(), Some("renewed"));
        assert_eq!(*asked_with.lock().unwrap(), [first]);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), keeper.expired())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_keeper_hands_the_relay_a_token_halfway_through_a_short_lifetime() {
        // Arrange
        let first = token("app", Some(2), "first");
        let (session, mut refreshes) = session_with("keeper-refreshes", Some(first.into())).await;
        let refresh = returning(vec![token("app", None, "renewed")]);

        // Act
        let keeper = TokenKeeper::run(session.clone(), refresh, claims_reader()).unwrap();
        let refreshed = within(refreshes.recv()).await;

        // Assert
        assert_eq!(refreshed.map(|(_, name)| name).as_deref(), Some("renewed"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), keeper.expired())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_token_the_relay_refused_is_refreshed_again_from_the_one_in_force() {
        // Arrange
        let first = token("app", Some(5), "first");
        let (session, mut refreshes) =
            session_with("keeper-retries", Some(first.clone().into())).await;
        let asked_with = Arc::new(std::sync::Mutex::new(Vec::new()));
        let answers = Arc::new(std::sync::Mutex::new(vec![
            token("app", None, REFUSED),
            token("app", None, "renewed"),
        ]));
        let refresh = RefreshToken::new({
            let asked_with = asked_with.clone();
            move |current| {
                asked_with.lock().unwrap().push(current);
                let next = answers.lock().unwrap().remove(0);
                async move { Ok(next) }
            }
        });

        // Act
        let _keeper = TokenKeeper::run(session, refresh, claims_reader()).unwrap();
        let refused = within(refreshes.recv()).await;
        let renewed = within(refreshes.recv()).await;

        // Assert
        assert_eq!(refused.map(|(_, name)| name).as_deref(), Some(REFUSED));
        assert_eq!(renewed.map(|(_, name)| name).as_deref(), Some("renewed"));
        assert_eq!(*asked_with.lock().unwrap(), [first.clone(), first]);
    }

    #[tokio::test]
    async fn the_keeper_reports_a_token_that_expired_while_refreshing_failed() {
        // Arrange
        let first = token("app", Some(2), "first");
        let (session, _refreshes) = session_with("keeper-expires", Some(first.into())).await;
        let refresh = RefreshToken::new(|_| async { anyhow::bail!("app server down") });

        // Act
        let keeper = TokenKeeper::run(session, refresh, claims_reader()).unwrap();

        // Assert
        within(keeper.expired()).await;
    }

    #[tokio::test]
    async fn the_keeper_does_not_start_for_a_token_it_cannot_read() {
        // Arrange
        let (session, _) = session_with("keeper-opaque", Some("opaque".to_string().into())).await;

        // Act
        let keeper = TokenKeeper::run(session, returning(Vec::new()), claims_reader());

        // Assert
        assert!(keeper.is_err());
    }

    fn claims(app_id: &str, expires_at: Option<u64>) -> TokenClaims {
        TokenClaims {
            app_id: app_id.to_string(),
            expires_at: expires_at.map(Duration::from_secs),
        }
    }

    #[test]
    fn a_refreshed_token_must_be_of_the_same_app_and_expire_later() {
        // Arrange
        let current = claims("app", Some(100));

        // Act / Assert
        assert!(current.later(claims("other", Some(200))).is_err());
        assert!(current.later(claims("app", Some(100))).is_err());
        assert!(current.later(claims("app", Some(50))).is_err());
        assert_eq!(
            current.later(claims("app", Some(200))).unwrap(),
            claims("app", Some(200))
        );
        assert_eq!(
            current.later(claims("app", None)).unwrap(),
            claims("app", None)
        );
    }

    #[test]
    fn a_token_is_refreshed_five_minutes_before_it_expires_or_halfway_through_a_shorter_lifetime() {
        // Act / Assert
        let secs = Duration::from_secs;
        assert_eq!(refresh_at(secs(3_600), secs(0)), secs(3_300));
        assert_eq!(refresh_at(secs(240), secs(0)), secs(120));
        assert_eq!(refresh_at(secs(100), secs(200)), secs(100));
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        fn seconds() -> impl Strategy<Value = Duration> {
            prop_oneof![
                (0u64..1_000).prop_map(Duration::from_millis),
                (0u64..1_200).prop_map(Duration::from_secs),
                Just(REFRESH_MARGIN * 2),
                Just(REFRESH_MARGIN * 2 + Duration::from_nanos(1)),
                (0u64..u64::MAX / 2).prop_map(Duration::from_secs),
            ]
        }

        proptest! {
            #[test]
            fn a_token_is_refreshed_in_the_second_half_of_its_lifetime_at_most_the_margin_early(
                now in seconds(),
                lifetime in seconds(),
            ) {
                // Arrange
                let expires_at = now + lifetime;

                // Act
                let at = refresh_at(expires_at, now);

                // Assert: never sooner than halfway, nor earlier than the margin; a long lifetime uses the whole margin
                prop_assert!(at <= expires_at);
                prop_assert!(at - now >= lifetime / 2);
                prop_assert!(expires_at - at <= REFRESH_MARGIN);
                if lifetime >= REFRESH_MARGIN * 2 {
                    prop_assert_eq!(expires_at - at, REFRESH_MARGIN);
                }
            }

            #[test]
            fn a_retry_waits_up_to_half_the_time_left_and_never_past_the_expiry(left in seconds()) {
                // Act
                let delay = retry_delay(left);

                // Assert
                prop_assert!(delay <= left);
                prop_assert!(delay <= RETRY_INTERVAL);
                prop_assert!(delay >= MIN_RETRY_INTERVAL.min(left));
                prop_assert!(delay >= (left / 2).min(RETRY_INTERVAL));
            }
        }
    }
}
