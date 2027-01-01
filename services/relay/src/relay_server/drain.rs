mod migration_targets;

use std::{iter, sync::Arc, time::Duration};

use moqt::TerminationErrorCode;
use tokio::task::JoinSet;
use tracing::Instrument;

use self::migration_targets::assign_migration_targets;
use crate::modules::{
    cascading::route_registry::{MigrationCandidate, RelayRouteRegistry},
    domain::session_peer::SessionPeer,
    session::{session_event::SessionEvent, session_repository::SessionRepository},
};

/// Per-call limit for the drain's route registry calls. An unreachable Redis
/// keeps a call redialing with backoff for about 9 s; past this limit the
/// GOAWAYs go out without the registry.
const ROUTE_REGISTRY_TIMEOUT: Duration = Duration::from_secs(1);

/// How much later than this relay another one of a group stopped together may
/// get its signal; 48 and 181 ms were measured on Kubernetes.
pub(super) const STOP_SIGNAL_SPREAD: Duration = Duration::from_secs(1);

async fn within_route_registry_timeout<T>(
    call: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(ROUTE_REGISTRY_TIMEOUT, call).await?
}

/// Withdraws this relay as a migration target, gives the relays stopped
/// together with it the time to do the same, and returns the relays that stay.
/// A client sent to a relay that is stopping too could not be sent on, as a
/// second GOAWAY is a protocol violation (draft-14 §9.4). Meanwhile this relay
/// serves its clients as before.
pub(crate) async fn withdraw_and_find_staying_relays(
    repo: &Arc<tokio::sync::Mutex<SessionRepository>>,
    route_registry: &dyn RelayRouteRegistry,
) -> Vec<MigrationCandidate> {
    let all_signalled = tokio::time::Instant::now() + STOP_SIGNAL_SPREAD;
    let withdrawn =
        within_route_registry_timeout(route_registry.withdraw_as_migration_target()).await;
    let client_sessions = *repo.lock().await.client_session_count().borrow();
    if client_sessions > 0 {
        tokio::time::sleep_until(all_signalled).await;
    }
    if let Err(error) = withdrawn {
        // The registry may lack the withdrawals of the other relays too.
        tracing::warn!(%error, "failed to withdraw this relay as a migration target; clients reuse the current URI");
        return Vec::new();
    }
    within_route_registry_timeout(route_registry.find_migration_candidates())
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "failed to look up a migration target; clients reuse the current URI");
            Vec::new()
        })
}

/// Session migration, draft-14 §3.5: the relay leaves the route registry's
/// active set, spreads its client sessions over `candidates` with GOAWAY and
/// waits for the clients to close. Clients still connected after `timeout`
/// are closed with GOAWAY_TIMEOUT.
pub(crate) async fn drain_client_sessions(
    repo: &Arc<tokio::sync::Mutex<SessionRepository>>,
    route_registry: &dyn RelayRouteRegistry,
    candidates: &[MigrationCandidate],
    timeout: Duration,
) {
    if let Err(error) = within_route_registry_timeout(route_registry.mark_draining()).await {
        tracing::warn!(%error, "failed to mark this relay as draining in the route registry");
    }

    let (sessions, relay_sessions, mut client_session_count) = {
        let repo = repo.lock().await;
        let with_mailboxes = |peer| {
            repo.sessions_with_peer(peer)
                .into_iter()
                .map(|(session_id, session)| (session, repo.mailbox(session_id)))
                .collect::<Vec<_>>()
        };
        (
            with_mailboxes(SessionPeer::Client),
            with_mailboxes(SessionPeer::Relay),
            repo.client_session_count(),
        )
    };
    let targets = assign_migration_targets(candidates, sessions.len());
    let migration_targets = targets
        .iter()
        .map(|(host, count)| format!("{host}={count}"))
        .collect::<Vec<_>>()
        .join(",");
    tracing::info!(
        client_sessions = sessions.len(),
        relay_sessions = relay_sessions.len(),
        %migration_targets,
        drain_timeout_secs = timeout.as_secs(),
        "sending GOAWAY to every session"
    );
    let mut target_hosts = targets
        .into_iter()
        .flat_map(|(host, count)| iter::repeat_n(host, count));
    // Each GOAWAY is sent on a task of its own: a session that takes none
    // holds up no other.
    let mut go_aways = JoinSet::new();
    // There is a target per client session, and those come first: a relay
    // peer is named no URI.
    for (session, mailbox_sender) in sessions.into_iter().chain(relay_sessions) {
        let new_session_uri = target_hosts
            .next()
            .map(|host| format!("{}://{host}", session.url_scheme()))
            .unwrap_or_default();
        go_aways.spawn(
            async move {
                if let Err(error) = session.go_away(new_session_uri).await {
                    tracing::warn!(%error, "failed to send GOAWAY");
                }
                if let Some(mailbox_sender) = mailbox_sender {
                    let _ = mailbox_sender.send(SessionEvent::ReleaseUnwatchedPublishes);
                }
            }
            .in_current_span(),
        );
    }

    let all_clients_left = tokio::time::timeout(timeout, async {
        while go_aways.join_next().await.is_some() {}
        while *client_session_count.borrow_and_update() > 0 {
            if client_session_count.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .is_ok();
    if all_clients_left {
        tracing::info!("every client session has left");
        return;
    }

    let remaining = repo.lock().await.sessions_with_peer(SessionPeer::Client);
    tracing::warn!(
        remaining_client_sessions = remaining.len(),
        "drain timed out; closing the remaining client sessions with GOAWAY_TIMEOUT"
    );
    for (_, session) in remaining {
        session.close(
            TerminationErrorCode::GoawayTimeout,
            "the relay is shutting down",
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moqt::TerminationErrorCode;

    use super::{STOP_SIGNAL_SPREAD, drain_client_sessions, withdraw_and_find_staying_relays};
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        domain::{session_id::SessionId, session_peer::SessionPeer},
        session::{session_event::SessionEvent, session_repository::SessionRepository},
        test_support::{
            mock_session::{
                detached_session_repository, mock_new_session, session_repository,
                session_repository_with_upstream_session_and_mailbox,
            },
            stub_route_registry::StubRouteRegistry,
            within,
        },
    };

    const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

    async fn drain(
        repository: &Arc<tokio::sync::Mutex<SessionRepository>>,
        registry: &StubRouteRegistry,
        timeout: Duration,
    ) {
        let candidates = withdraw_and_find_staying_relays(repository, registry).await;
        drain_client_sessions(repository, registry, &candidates, timeout).await;
    }

    #[tokio::test(start_paused = true)]
    async fn drain_marks_the_relay_draining_and_returns_once_the_clients_left() {
        // Arrange
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = Arc::new(StubRouteRegistry::with_migration_candidates(&[
            "relay-b.example:4433",
        ]));
        let drained = {
            let (repository, registry) = (repository.clone(), registry.clone());
            tokio::spawn(async move { drain(&repository, &registry, DRAIN_TIMEOUT).await })
        };
        while recorded.go_aways().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Act: the client closes its session after the GOAWAY
        repository.lock().await.remove(SessionId::new(1));
        tokio::time::timeout(Duration::from_secs(1), drained)
            .await
            .expect("drain must return once the last client session is gone")
            .unwrap();

        // Assert
        assert!(registry.is_draining());
        assert_eq!(recorded.go_aways(), vec!["moqt://relay-b.example:4433"]);
        assert!(recorded.closes().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn drain_closes_the_clients_that_stay_past_the_timeout() {
        // Arrange
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = StubRouteRegistry::with_migration_candidates(&[]);

        // Act
        drain(&repository, &registry, Duration::from_millis(50)).await;

        // Assert: no migration target, so the GOAWAY names no URI
        assert_eq!(recorded.go_aways(), vec![""]);
        assert_eq!(
            recorded.closes(),
            vec![(
                TerminationErrorCode::GoawayTimeout,
                "the relay is shutting down".to_string()
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_client_sessions_spread_over_the_migration_candidates() {
        // Arrange
        let mut repository = detached_session_repository();
        let mut recorded_sessions = Vec::new();
        for session_id in 1..=4 {
            let (new_session, recorded) =
                mock_new_session(SessionId::new(session_id), VerifiedToken::full_access());
            repository.add(new_session);
            recorded_sessions.push(recorded);
        }
        let repository = Arc::new(tokio::sync::Mutex::new(repository));
        let registry = StubRouteRegistry::with_migration_candidates(&[
            "relay-b.example:4433",
            "relay-c.example:4433",
        ]);

        // Act
        drain(&repository, &registry, Duration::from_millis(10)).await;

        // Assert
        let mut go_aways = recorded_sessions
            .iter()
            .flat_map(|recorded| recorded.go_aways())
            .collect::<Vec<_>>();
        go_aways.sort();
        assert_eq!(
            go_aways,
            [
                "moqt://relay-b.example:4433",
                "moqt://relay-b.example:4433",
                "moqt://relay-c.example:4433",
                "moqt://relay-c.example:4433",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_client_is_sent_to_a_relay_that_stops_a_little_later() {
        // Arrange: of two empty relays the first by name takes the session
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = StubRouteRegistry::with_migration_candidates(&[
            "a-stopping.example:4433",
            "b-staying.example:4433",
        ]);

        // Act
        tokio::join!(
            drain(&repository, &registry, Duration::from_millis(10)),
            async {
                tokio::time::sleep(STOP_SIGNAL_SPREAD - Duration::from_millis(1)).await;
                assert!(registry.is_withdrawn() && !registry.is_draining());
                registry.remove_migration_candidate("a-stopping.example:4433");
            }
        );

        // Assert
        assert_eq!(recorded.go_aways(), vec!["moqt://b-staying.example:4433"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_that_could_not_withdraw_names_no_relay() {
        // Arrange
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = StubRouteRegistry::failing_withdrawal(&["relay-b.example:4433"]);

        // Act
        drain(&repository, &registry, Duration::from_millis(10)).await;

        // Assert
        assert_eq!(recorded.go_aways(), vec![""]);
    }

    #[tokio::test(start_paused = true)]
    async fn relay_peers_receive_an_empty_go_away_and_are_not_waited_for() {
        // Arrange
        let mut repository = detached_session_repository();
        let (mut new_session, recorded) =
            mock_new_session(SessionId::new(1), VerifiedToken::full_access());
        new_session.peer = SessionPeer::Relay;
        repository.add(new_session);
        let repository = Arc::new(tokio::sync::Mutex::new(repository));
        let registry = StubRouteRegistry::with_migration_candidates(&["relay-b.example:4433"]);

        // Act
        let drained = tokio::time::timeout(
            Duration::from_secs(1),
            drain(&repository, &registry, DRAIN_TIMEOUT),
        )
        .await;

        // Assert
        assert!(drained.is_ok(), "a relay peer must not hold the drain");
        assert_eq!(recorded.go_aways(), vec![""]);
        assert!(recorded.closes().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_session_is_told_to_release_unwatched_publishes_when_the_relay_drains() {
        // Arrange
        let (mut repository, mut sessions_added) = session_repository();
        let (mut new_session, _recorded) =
            mock_new_session(SessionId::new(1), VerifiedToken::full_access());
        new_session.peer = SessionPeer::Relay;
        repository.add(new_session);
        let mut added = sessions_added
            .try_recv()
            .expect("add announces the session");
        let repository = Arc::new(tokio::sync::Mutex::new(repository));
        let registry = StubRouteRegistry::with_migration_candidates(&[]);

        // Act
        drain(&repository, &registry, Duration::from_millis(10)).await;

        // Assert: the session releases the forwarded PUBLISHes nobody watches
        let event = within(added.mailbox_receiver.recv()).await;
        assert!(matches!(
            event,
            Some(SessionEvent::ReleaseUnwatchedPublishes)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_route_registry_does_not_hold_back_the_go_aways() {
        // Arrange
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = StubRouteRegistry::unreachable(&["relay-b.example:4433"]);
        let started = tokio::time::Instant::now();

        // Act
        drain(&repository, &registry, Duration::from_secs(5)).await;

        // Assert: 1 s for the withdrawal, 1 s for the draining mark, plus the 5 s drain timeout; no target, so the GOAWAY names no URI
        assert_eq!(recorded.go_aways(), vec![""]);
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_route_registry_lost_during_the_wait_does_not_hold_back_the_go_aways() {
        // Arrange
        let (repository, recorded, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(1));
        let registry = StubRouteRegistry::with_migration_candidates(&["relay-b.example:4433"]);
        let started = tokio::time::Instant::now();

        // Act
        tokio::join!(
            drain(&repository, &registry, Duration::from_secs(5)),
            async {
                tokio::time::sleep(STOP_SIGNAL_SPREAD / 2).await;
                registry.become_unreachable();
            }
        );

        // Assert: 1 s for the wait, 1 s each for the lookup and the draining mark, plus the 5 s drain timeout
        assert_eq!(recorded.go_aways(), vec![""]);
        assert_eq!(started.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_takes_no_go_away_keeps_no_other_from_getting_it() {
        // Arrange
        let mut repository = detached_session_repository();
        let (stuck_session, stuck) =
            mock_new_session(SessionId::new(1), VerifiedToken::full_access());
        stuck.hold_go_away();
        repository.add(stuck_session);
        let (other_session, other) =
            mock_new_session(SessionId::new(2), VerifiedToken::full_access());
        repository.add(other_session);
        let repository = Arc::new(tokio::sync::Mutex::new(repository));
        let registry = StubRouteRegistry::with_migration_candidates(&[]);

        // Act
        let drained = tokio::time::timeout(
            DRAIN_TIMEOUT * 2,
            drain(&repository, &registry, DRAIN_TIMEOUT),
        )
        .await;

        // Assert
        assert!(drained.is_ok(), "the drain timeout bounds the GOAWAYs");
        assert_eq!(other.go_aways(), vec![""]);
        assert_eq!(
            stuck.closes(),
            vec![(
                TerminationErrorCode::GoawayTimeout,
                "the relay is shutting down".to_string()
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_without_clients_returns_at_once() {
        // Arrange
        let repository = Arc::new(tokio::sync::Mutex::new(detached_session_repository()));
        let registry = StubRouteRegistry::with_migration_candidates(&[]);
        let started = tokio::time::Instant::now();

        // Act
        drain(&repository, &registry, DRAIN_TIMEOUT).await;

        // Assert
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn each_client_session_hears_that_its_go_away_was_sent() {
        // Arrange
        let (repository, _recorded, mut mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(SessionId::new(7));
        let registry = StubRouteRegistry::with_migration_candidates(&[]);

        // Act
        drain(&repository, &registry, Duration::from_millis(10)).await;

        // Assert
        let event = mailbox_receiver
            .try_recv()
            .expect("the drain must tell the session that its GOAWAY was sent");
        assert!(matches!(event, SessionEvent::ReleaseUnwatchedPublishes));
    }
}
