mod connection_watch_task;
mod token_refresh_task;

use std::{
    future::Future,
    ops::Deref,
    sync::{Arc, Mutex},
};

use moqt::{
    AuthorizationTokenSource, CertificateVerification, ClientConfig, DEFAULT_VERSIONS,
    RefreshToken, TransportClose, Version, client,
};
use tokio::sync::watch;

use crate::telemetry::SessionScope;
use connection_watch_task::ConnectionWatchTask;
use token_refresh_task::TokenRefreshTask;

#[derive(Clone, Default)]
pub struct ConnectOptions {
    /// The JWT presented in CLIENT_SETUP.
    pub token: Option<String>,
    /// Called with the current token five minutes before its `exp`, or
    /// halfway through a shorter lifetime, and again while a refresh fails,
    /// until the token expires; see `moqt::TokenKeeper`. Needs `token`.
    pub refresh_token: Option<RefreshToken>,
    pub certificate_verification: CertificateVerification,
    /// The drafts offered, most preferred first; draft-18, then draft-14,
    /// when empty.
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionEnd {
    /// `Session::close` was called.
    Closed,
    /// Relay connection ended and could not be restored within 60 s (or closed with a non-`EXPIRED_AUTH_TOKEN` code).
    ConnectionLost(TransportClose),
    /// Token expired while `RefreshToken` kept failing.
    TokenExpired,
}

/// Connect to a relay (`moqt://` QUIC, `https://` WebTransport, `wss://` WebSocket).
/// The error of a connection the relay refused downcasts to
/// [`ConnectError`](crate::ConnectError), whose `Unauthorized` says the same
/// token is refused again.
/// Fails if unreachable/rejected, if `refresh_token` is set without `token`, or if `token` lacks an `appId` claim.
pub async fn connect(url: &str, options: ConnectOptions) -> anyhow::Result<Session> {
    let refresh = options.refresh_token;
    if refresh.is_some() && options.token.is_none() {
        anyhow::bail!("refresh_token needs a token");
    }
    let current_token = options.token.map(|token| Arc::new(Mutex::new(token)));
    let config = ClientConfig {
        certificate_verification: options.certificate_verification,
        authorization_token: current_token.clone().map(AuthorizationTokenSource::shared),
        versions: if options.versions.is_empty() {
            DEFAULT_VERSIONS.to_vec()
        } else {
            options.versions
        },
        ..ClientConfig::default()
    };
    let scope = SessionScope::new(current_token.as_ref());
    scope
        .scoped(async move {
            let client = Arc::new(client::Session::connect(url, &config).await?);
            let (end_sender, _) = watch::channel(None);
            let token_refresh = match refresh
                .map(|refresh| client.keep_token_fresh(refresh, auth_token::token_claims_reader()))
            {
                Some(Ok(keeper)) => Some(TokenRefreshTask::run(
                    keeper,
                    client.clone(),
                    end_sender.clone(),
                )),
                Some(Err(error)) => {
                    client.close().await;
                    return Err(error);
                }
                None => None,
            };
            Ok(Session {
                _connection_watch: ConnectionWatchTask::run(client.clone(), end_sender.clone()),
                _token_refresh: token_refresh,
                client,
                end_sender,
                scope,
            })
        })
        .await
}

/// Relay session wrapping `moqt::client::Session` (via `Deref`) with automatic token refresh,
/// `GOAWAY` handling, and up to 60 s reconnection restoring namespaces and subscriptions.
pub struct Session {
    client: Arc<client::Session>,
    end_sender: watch::Sender<Option<SessionEnd>>,
    _connection_watch: ConnectionWatchTask,
    _token_refresh: Option<TokenRefreshTask>,
    scope: SessionScope,
}

impl Session {
    pub(crate) fn client(&self) -> &Arc<client::Session> {
        &self.client
    }

    /// Waits for the session to end; returns at once if it already has.
    pub async fn closed(&self) -> SessionEnd {
        let mut end_receiver = self.end_sender.subscribe();
        let end = end_receiver
            .wait_for(Option::is_some)
            .await
            .map(|end| end.clone());
        end.ok().flatten().unwrap_or(SessionEnd::Closed)
    }

    /// Polls `future` in the session's telemetry scope: with
    /// [`telemetry::layer`](crate::telemetry::layer) installed, its logs and
    /// spans, and those of the `moqt` tasks it starts, are reported with the
    /// session's latest token. Tasks it starts with `tokio::spawn` need their
    /// own `scoped`. The returned future does not borrow the session, so it
    /// can be passed to `tokio::spawn`.
    pub fn scoped<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        self.scope.scoped(future)
    }

    /// The scope `scoped` polls in, for what outlives this borrow of the
    /// session.
    pub fn telemetry_scope(&self) -> SessionScope {
        self.scope
    }

    /// Closes the session with NO_ERROR; `closed` resolves with
    /// `SessionEnd::Closed`.
    pub async fn close(&self) {
        end(&self.end_sender, SessionEnd::Closed);
        self.client.close().await;
    }
}

impl Deref for Session {
    type Target = client::Session;

    fn deref(&self) -> &client::Session {
        &self.client
    }
}

fn end(end_sender: &watch::Sender<Option<SessionEnd>>, session_end: SessionEnd) {
    end_sender.send_if_modified(|end| {
        if end.is_some() {
            return false;
        }
        *end = Some(session_end);
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConnectError, PublishTrackOptions, RequestFailure,
        media::{AnnounceError, create_broadcast},
        test_support::{Refusal, RefusingRelay, TEST_TIMEOUT, TestRelay, signed_token},
    };
    use auth_token::unix_now;

    async fn within<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, future)
            .await
            .expect("timed out")
    }

    #[test]
    fn the_first_end_of_a_session_stays() {
        // Arrange
        let (end_sender, end_receiver) = watch::channel(None);

        // Act
        end(&end_sender, SessionEnd::TokenExpired);
        end(&end_sender, SessionEnd::Closed);

        // Assert
        assert_eq!(*end_receiver.borrow(), Some(SessionEnd::TokenExpired));
    }

    fn insecure() -> ConnectOptions {
        ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..ConnectOptions::default()
        }
    }

    #[tokio::test]
    async fn a_refused_token_downcasts_to_unauthorized() {
        // Arrange
        let relay = RefusingRelay::spawn("refused-connect", Refusal::Connect);

        // Act
        let error = within(connect(relay.url(), insecure()))
            .await
            .err()
            .unwrap();

        // Assert
        assert!(
            matches!(
                error.downcast_ref::<ConnectError>(),
                Some(ConnectError::Unauthorized(_))
            ),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_refused_announce_downcasts_to_its_failure() {
        // Arrange
        let relay = RefusingRelay::spawn("refused-announce", Refusal::Namespaces);
        let session = within(connect(relay.url(), insecure())).await.unwrap();

        // Act
        let builder = create_broadcast(&session, &["anon", "robot"]);
        let error = within(builder.announce()).await.err().unwrap();

        // Assert
        assert!(
            matches!(
                error.downcast_ref::<AnnounceError>(),
                Some(AnnounceError::Request {
                    failure: RequestFailure::Rejected { .. },
                    ..
                })
            ),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_refresh_without_a_token_is_refused_before_connecting() {
        // Arrange
        let options = ConnectOptions {
            refresh_token: Some(RefreshToken::new(|token| async { Ok(token) })),
            ..Default::default()
        };

        // Act
        let result = connect("moqt://127.0.0.1:1", options).await;

        // Assert
        assert!(result.is_err_and(|error| error.to_string().contains("needs a token")));
    }

    #[tokio::test]
    async fn a_track_on_demand_reports_its_subscriber_and_is_served_again_after_it_ends() {
        // Arrange
        let mut relay = TestRelay::spawn("track-on-demand");
        let session = relay.connect().await;
        let options = PublishTrackOptions {
            on_demand: true,
            ..PublishTrackOptions::default()
        };
        let writer = session
            .publish_track(&["anon", "room"], "audio_ja", options)
            .await
            .unwrap();
        let unwanted = within(writer.demand_change()).await.unwrap();

        // Act
        let subscription = relay.subscribe("anon/room", "audio_ja").await;
        let subscribed = within(writer.demand_change()).await.unwrap();
        relay.unsubscribe(&subscription).await;
        let unsubscribed = within(writer.demand_change()).await.unwrap();
        let ended = relay.subscribe("anon/room", "audio_ja").await;
        within(writer.end()).await.unwrap();
        let done = relay.next_request().await;
        let writer = session
            .publish_track(&["anon", "room"], "audio_ja", options)
            .await
            .unwrap();
        let republished = within(writer.demand_change()).await.unwrap();
        let _resubscribed = relay.subscribe("anon/room", "audio_ja").await;
        let resubscribed = within(writer.demand_change()).await.unwrap();

        // Assert
        assert_eq!([unwanted, subscribed, unsubscribed], [false, true, false]);
        assert_eq!(
            done,
            format!("PUBLISH_DONE {} TrackEnded", ended.request_id())
        );
        assert_eq!([republished, resubscribed], [false, true]);
    }

    #[tokio::test]
    async fn a_refreshed_token_is_sent_to_the_relay() {
        // Arrange: the first token is refreshed halfway through its 2 s, the second never expires
        let mut relay = TestRelay::spawn("token-refresh");
        let refreshed = signed_token("app", None);
        let returned = refreshed.clone();
        let options = ConnectOptions {
            token: Some(signed_token("app", Some(unix_now() + 2))),
            refresh_token: Some(RefreshToken::new(move |_| {
                let returned = returned.clone();
                async move { Ok(returned) }
            })),
            ..Default::default()
        };

        // Act
        let _session = relay.connect_with(options).await;

        // Assert: as a TRACK_STATUS of namespace [app_id]
        assert_eq!(
            relay.next_request().await,
            format!("TRACK_STATUS app {refreshed}")
        );
    }

    #[tokio::test]
    async fn a_token_that_expires_while_refreshing_fails_ends_the_session() {
        // Arrange
        let relay = TestRelay::spawn("token-expired");
        let options = ConnectOptions {
            token: Some(signed_token("app", Some(unix_now() + 2))),
            refresh_token: Some(RefreshToken::new(|_| async {
                anyhow::bail!("app server down")
            })),
            ..Default::default()
        };
        let session = relay.connect_with(options).await;

        // Act
        let ended = within(session.closed()).await;

        // Assert
        assert_eq!(ended, SessionEnd::TokenExpired);
    }

    #[tokio::test]
    async fn a_closed_session_ends_with_closed() {
        // Arrange
        let relay = TestRelay::spawn("session-close");
        let session = relay.connect().await;

        // Act
        session.close().await;

        // Assert
        assert_eq!(within(session.closed()).await, SessionEnd::Closed);
    }
}
