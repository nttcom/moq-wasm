use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use moqt::{
    Session,
    executor::{self, AbortOnDrop, MaybeSend},
};
use tokio::sync::Mutex;

use super::{RelayConnection, token_app_id};

#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Dropping it stops the refreshes.
pub struct TokenRefreshTask {
    _join_handle: Option<AbortOnDrop>,
}

impl TokenRefreshTask {
    /// Every 10 s calls `renew` with the token in force. A different token is
    /// passed to `RelayConnection::refresh_auth_token`; returning
    /// the same token keeps it. A failed `renew` or refresh is tried again at
    /// the next poll. Does nothing for a connection that was given no token.
    pub fn run<F, Fut>(connection: RelayConnection, renew: F) -> Self
    where
        F: Fn(String) -> Fut + MaybeSend + 'static,
        Fut: Future<Output = Result<String>> + MaybeSend + 'static,
    {
        let Some(current) = connection.auth_token.clone() else {
            return Self { _join_handle: None };
        };
        Self::poll(current, renew, move |token| {
            let connection = connection.clone();
            async move { connection.refresh_auth_token(token).await }
        })
    }

    /// `run` for a session that no `RelayConnection` owns, such as one shared
    /// between a broadcast and the caller's own subscriptions. `current` is
    /// the token the session's `AuthorizationTokenSource::shared` presents on
    /// its next connection; a token the relay accepts replaces it.
    pub fn run_for_session<F, Fut>(
        session: Arc<Session>,
        current: Arc<Mutex<String>>,
        renew: F,
    ) -> Self
    where
        F: Fn(String) -> Fut + MaybeSend + 'static,
        Fut: Future<Output = Result<String>> + MaybeSend + 'static,
    {
        Self::poll(current.clone(), renew, move |token| {
            let session = session.clone();
            let current = current.clone();
            async move {
                session
                    .subscriber()
                    .refresh_authorization_token(token_app_id(&token)?, &token)
                    .await
                    .context("refresh the authorization token")?;
                *current.lock().await = token;
                Ok(())
            }
        })
    }

    /// Calls `refresh` with each token `renew` returns that differs from
    /// `current`; `refresh` stores it in `current` once it is in force.
    fn poll<F, Fut, R, RFut>(current: Arc<Mutex<String>>, renew: F, refresh: R) -> Self
    where
        F: Fn(String) -> Fut + MaybeSend + 'static,
        Fut: Future<Output = Result<String>> + MaybeSend + 'static,
        R: Fn(String) -> RFut + MaybeSend + 'static,
        RFut: Future<Output = Result<()>> + MaybeSend + 'static,
    {
        let join_handle = executor::spawn("broadcast-token-refresh", async move {
            loop {
                executor::sleep(POLL_INTERVAL).await;
                let in_force = current.lock().await.clone();
                let token = match renew(in_force.clone()).await {
                    Ok(token) if token != in_force => token,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "cannot renew the authorization token");
                        continue;
                    }
                };
                match refresh(token).await {
                    Ok(()) => tracing::info!("authorization token refreshed"),
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "authorization token refresh failed");
                    }
                }
            }
        })
        .abort_on_drop();
        Self {
            _join_handle: Some(join_handle),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use anyhow::bail;

    use super::*;
    use crate::{
        broadcast::Broadcast,
        relay_connection::MoqtTarget,
        test_support::{FakeRelay, REFUSED_TOKEN, TEST_TIMEOUT, connect, token},
    };

    const REFRESH_REQUEST: &str = "TRACK_STATUS app/update_auth_token renewed";

    async fn open_connection(relay: &FakeRelay) -> RelayConnection {
        let connection = RelayConnection::new(Some(MoqtTarget {
            url: relay.url.clone(),
            auth_token: Some("secret".to_string()),
            verify_certificate: false,
        }));
        Broadcast::new(connection.clone(), vec!["live".to_string()])
            .announce()
            .await
            .unwrap();
        connection
    }

    /// Returns the tokens `renew` is called with, in order.
    fn run_recording<F>(
        connection: RelayConnection,
        renew: F,
    ) -> (TokenRefreshTask, Arc<StdMutex<Vec<String>>>)
    where
        F: Fn(&str, usize) -> Result<String> + Send + 'static,
    {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let recorded = calls.clone();
        let task = TokenRefreshTask::run(connection, move |current| {
            let call = {
                let mut calls = recorded.lock().unwrap();
                calls.push(current.clone());
                calls.len()
            };
            let renewed = renew(&current, call);
            async move { renewed }
        });
        (task, calls)
    }

    async fn wait_for_calls(calls: &StdMutex<Vec<String>>, count: usize) -> Vec<String> {
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let seen = calls.lock().unwrap().clone();
                if seen.len() >= count {
                    return seen;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("renew must keep being called")
    }

    #[tokio::test]
    async fn a_renewed_token_is_sent_to_the_relay_and_becomes_the_token_in_force() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-renewed");
        let connection = open_connection(&relay).await;

        // Act
        let (_task, calls) = run_recording(connection, |_, _| Ok(token("renewed")));
        relay.wait_for_request(REFRESH_REQUEST).await;
        let calls = wait_for_calls(&calls, 4).await;

        // Assert: once in force, the renewed token is not sent again
        assert_eq!(calls[0], "secret");
        assert_eq!(calls[3], token("renewed"));
        assert!(
            !relay
                .received_requests()
                .contains(&REFRESH_REQUEST.to_string())
        );
    }

    #[tokio::test]
    async fn the_token_in_force_returned_by_renew_is_not_sent() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-unchanged");
        let connection = open_connection(&relay).await;

        // Act
        let (_task, calls) = run_recording(connection, |current, _| Ok(current.to_string()));
        wait_for_calls(&calls, 3).await;

        // Assert
        assert!(
            !relay
                .received_requests()
                .iter()
                .any(|request| request.starts_with("TRACK_STATUS"))
        );
    }

    #[tokio::test]
    async fn a_failed_renew_is_tried_again_at_the_next_poll() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-renew-fails");
        let connection = open_connection(&relay).await;

        // Act
        let (_task, _calls) = run_recording(connection, |_, call| {
            if call == 1 {
                bail!("the issuer is unreachable");
            }
            Ok(token("renewed"))
        });

        // Assert
        relay.wait_for_request(REFRESH_REQUEST).await;
    }

    #[tokio::test]
    async fn a_token_the_relay_refuses_is_sent_again_at_the_next_poll() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-refused");
        let connection = open_connection(&relay).await;
        let refused = format!("TRACK_STATUS app/update_auth_token {REFUSED_TOKEN}");

        // Act
        let (_task, _calls) = run_recording(connection, |_, _| Ok(token(REFUSED_TOKEN)));

        // Assert
        relay.wait_for_request(&refused).await;
        relay.wait_for_request(&refused).await;
    }

    #[tokio::test]
    async fn renew_is_never_called_for_a_connection_that_was_given_no_token() {
        // Arrange
        let relay = FakeRelay::spawn("task-without-token");

        // Act
        let (_task, calls) = run_recording(relay.connection(), |_, _| Ok(token("renewed")));
        tokio::time::sleep(POLL_INTERVAL * 10).await;

        // Assert
        assert!(calls.lock().unwrap().is_empty());
    }

    fn run_polling<F>(
        current: Arc<Mutex<String>>,
        renew: F,
    ) -> (TokenRefreshTask, Arc<StdMutex<Vec<String>>>)
    where
        F: Fn(&str) -> Result<String> + Send + 'static,
    {
        let refreshed = Arc::new(StdMutex::new(Vec::new()));
        let recorded = refreshed.clone();
        let task = TokenRefreshTask::poll(
            current.clone(),
            move |in_force| {
                let renewed = renew(&in_force);
                async move { renewed }
            },
            move |token| {
                recorded.lock().unwrap().push(token.clone());
                let current = current.clone();
                async move {
                    if token == REFUSED_TOKEN {
                        bail!("refused");
                    }
                    *current.lock().await = token;
                    Ok(())
                }
            },
        );
        (task, refreshed)
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_poll_waits_one_interval() {
        // Arrange
        let current = Arc::new(Mutex::new("old".to_string()));

        // Act
        let (_task, refreshed) = run_polling(current.clone(), |_| Ok("new".to_string()));
        tokio::time::sleep(POLL_INTERVAL / 2).await;
        let before = refreshed.lock().unwrap().clone();
        tokio::time::sleep(POLL_INTERVAL).await;

        // Assert
        assert!(before.is_empty());
        assert_eq!(*refreshed.lock().unwrap(), ["new"]);
        assert_eq!(*current.lock().await, "new");
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_in_force_is_refreshed_only_once() {
        // Arrange
        let current = Arc::new(Mutex::new("old".to_string()));

        // Act
        let (_task, refreshed) = run_polling(current, |_| Ok("new".to_string()));
        tokio::time::sleep(POLL_INTERVAL * 5).await;

        // Assert
        assert_eq!(*refreshed.lock().unwrap(), ["new"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renew_is_retried_one_interval_later() {
        // Arrange
        let current = Arc::new(Mutex::new("old".to_string()));
        let calls = StdMutex::new(0);

        // Act
        let (_task, refreshed) = run_polling(current, move |_| {
            let mut calls = calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                bail!("the issuer is unreachable");
            }
            Ok("new".to_string())
        });
        tokio::time::sleep(POLL_INTERVAL + POLL_INTERVAL / 2).await;
        let after_failure = refreshed.lock().unwrap().clone();
        tokio::time::sleep(POLL_INTERVAL).await;

        // Assert
        assert!(after_failure.is_empty());
        assert_eq!(*refreshed.lock().unwrap(), ["new"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_refresh_keeps_the_token_in_force_and_is_retried() {
        // Arrange
        let current = Arc::new(Mutex::new("old".to_string()));

        // Act
        let (_task, refreshed) = run_polling(current.clone(), |_| Ok(REFUSED_TOKEN.to_string()));
        tokio::time::sleep(POLL_INTERVAL * 3 + POLL_INTERVAL / 2).await;

        // Assert
        assert_eq!(
            *refreshed.lock().unwrap(),
            [REFUSED_TOKEN, REFUSED_TOKEN, REFUSED_TOKEN]
        );
        assert_eq!(*current.lock().await, "old");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_task_stops_the_polls() {
        // Arrange
        let current = Arc::new(Mutex::new("old".to_string()));
        let (task, refreshed) = run_polling(current, |_| Ok(REFUSED_TOKEN.to_string()));

        // Act
        drop(task);
        tokio::time::sleep(POLL_INTERVAL * 3).await;

        // Assert
        assert!(refreshed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_session_sends_the_renewed_token_and_keeps_it_for_its_next_connection() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-session");
        let session = connect(&relay.url).await;
        let current = Arc::new(Mutex::new("secret".to_string()));

        // Act
        let _task = TokenRefreshTask::run_for_session(session, current.clone(), |_| async {
            Ok(token("renewed"))
        });
        relay.wait_for_request(REFRESH_REQUEST).await;

        // Assert
        tokio::time::timeout(TEST_TIMEOUT, async {
            while *current.lock().await != token("renewed") {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("the accepted token must become the one in force");
    }

    #[tokio::test]
    async fn a_session_keeps_the_token_in_force_when_the_relay_refuses_the_renewed_one() {
        // Arrange
        let mut relay = FakeRelay::spawn("task-session-refused");
        let session = connect(&relay.url).await;
        let current = Arc::new(Mutex::new("secret".to_string()));
        let refused = format!("TRACK_STATUS app/update_auth_token {REFUSED_TOKEN}");

        // Act
        let _task = TokenRefreshTask::run_for_session(session, current.clone(), |_| async {
            Ok(token(REFUSED_TOKEN))
        });
        relay.wait_for_request(&refused).await;
        relay.wait_for_request(&refused).await;

        // Assert
        assert_eq!(*current.lock().await, "secret");
    }
}
