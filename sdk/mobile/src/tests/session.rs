//! Connecting, raw tracks and errors.

use moq_wasm::test_support::{LocalRelay, Refusal, RefusingRelay, signed_token};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::player::player_options;
use super::support::{
    announce, connect_to, namespace, publish_options, source_options, subscribe_options, within,
};
use crate::*;

struct FailingRefresher {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl TokenRefresher for FailingRefresher {
    async fn refresh(&self, _token: String) -> Result<String, TokenRefreshError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(TokenRefreshError::Failed {
            reason: "app server down".to_string(),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_published_track_is_read_back_and_ends_with_none() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-track").await;
    let publisher = connect_to(&relay).await;
    let subscriber = connect_to(&relay).await;
    let room = namespace(&["anon", "room", "chat"]);
    let builder = publisher.create_broadcast(room.clone(), None).unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let writer =
        within(publisher.publish_track(room.clone(), "messages".into(), publish_options(60_000)))
            .await
            .unwrap();
    let messages =
        within(subscriber.subscribe(room.clone(), "messages".into(), subscribe_options()))
            .await
            .unwrap();

    // Act
    writer.write_group(b"hello".to_vec()).await.unwrap();
    let object = within(messages.next()).await.unwrap();
    writer.close().await.unwrap();
    let ended = within(messages.next()).await;
    let done = within(messages.done()).await;

    // Assert
    assert_eq!(object.payload, b"hello");
    assert!(ended.is_none());
    assert_eq!(done.map(|done| done.code), Some("TRACK_ENDED".to_string()));
    within(broadcast.close()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_refresher_that_fails_ends_the_session_expired() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-refresher").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let expires = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 2;
    let session = connect(
        relay.url().to_string(),
        ConnectOptions {
            token: Some(signed_token("app", Some(expires))),
            certificate_verification: Some(CertificateVerification::Disabled),
        },
        Some(Arc::new(FailingRefresher {
            calls: calls.clone(),
        })),
    )
    .await
    .unwrap();

    // Act
    let end = within(session.closed()).await;

    // Assert
    assert_eq!(end, SessionEnd::TokenExpired);
    assert!(calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_map_to_their_moq_error_variants() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-errors").await;

    // Act / Assert: a bad URL fails to connect
    let connected = connect(
        "invalid://relay".to_string(),
        ConnectOptions {
            token: None,
            certificate_verification: Some(CertificateVerification::Disabled),
        },
        None,
    )
    .await;
    assert!(matches!(connected, Err(MoqError::Connect { .. })));

    // Act / Assert: a refresher needs a token
    let refused = connect(
        relay.url().to_string(),
        ConnectOptions {
            token: None,
            certificate_verification: Some(CertificateVerification::Disabled),
        },
        Some(Arc::new(FailingRefresher {
            calls: Arc::new(AtomicUsize::new(0)),
        })),
    )
    .await;
    assert!(matches!(refused, Err(MoqError::InvalidArgument { .. })));

    // Arrange: a session for the remaining failures
    let session = connect_to(&relay).await;

    // Act / Assert: SUBSCRIBE to a missing track is rejected
    let rejected = within(session.subscribe(
        namespace(&["anon", "nobody"]),
        "missing".into(),
        subscribe_options(),
    ))
    .await;
    match rejected {
        Err(MoqError::RequestRejected {
            reason,
            request,
            code,
        }) => {
            assert_eq!(request, "SUBSCRIBE");
            assert_eq!(code, 0x4);
            assert!(reason.starts_with("SUBSCRIBE failed:"));
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_) => panic!("expected a rejection"),
    }

    // Act / Assert: publishing a track with another retention conflicts
    let room = namespace(&["anon", "retention"]);
    let _writer =
        within(session.publish_track(room.clone(), "track".into(), publish_options(60_000)))
            .await
            .unwrap();
    let conflicting =
        within(session.publish_track(room, "track".into(), publish_options(10_000))).await;
    assert!(matches!(conflicting, Err(MoqError::PublishTrack { .. })));

    // Act / Assert: an unreadable catalog is refused
    let catalog = Catalog::parse(b"not json".to_vec());
    assert!(matches!(catalog, Err(MoqError::CatalogParse { .. })));

    // Arrange: a broadcast with a video-only source
    let builder = session
        .create_broadcast(namespace(&["anon", "media"]), None)
        .unwrap();
    let broadcast = within(builder.announce()).await.unwrap();
    let source = broadcast.add_media_source(source_options(None)).unwrap();

    // Act / Assert: audio on a video-only source is invalid media
    let invalid = source.configure_audio("opus".into(), 48_000, 1, None);
    assert!(matches!(invalid, Err(MoqError::InvalidMedia { .. })));

    // Act / Assert: a closed source stopped publishing
    within(broadcast.close()).await.unwrap();
    let stopped = source.configure_audio("opus".into(), 48_000, 1, None);
    assert!(matches!(stopped, Err(MoqError::MediaStopped { .. })));
    let keyframe = within(source.keyframe_request()).await;
    assert!(matches!(keyframe, Err(MoqError::MediaStopped { .. })));
}

fn insecure(token: Option<&str>) -> ConnectOptions {
    ConnectOptions {
        token: token.map(str::to_string),
        certificate_verification: Some(CertificateVerification::Disabled),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_token_is_told_apart_from_a_failure_to_connect() {
    // Arrange
    let relay = RefusingRelay::spawn("mobile-unauthorized", Refusal::Connect);

    // Act
    let connected = within(connect(relay.url().to_string(), insecure(None), None)).await;

    // Assert
    assert!(
        matches!(connected, Err(MoqError::Unauthorized { .. })),
        "{:?}",
        connected.err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_on_a_closed_session_is_not_a_rejection() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-closed").await;
    let session = connect_to(&relay).await;
    session.close().await;

    // Act
    let subscribed = within(session.subscribe(
        namespace(&["anon", "room"]),
        "video".into(),
        subscribe_options(),
    ))
    .await;

    // Assert
    assert!(
        matches!(subscribed, Err(MoqError::SessionClosed { .. })),
        "{:?}",
        subscribed.err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_announce_is_a_rejection() {
    // Arrange
    let relay = RefusingRelay::spawn("mobile-announce", Refusal::Namespaces);
    let session = within(connect(relay.url().to_string(), insecure(None), None))
        .await
        .unwrap();
    let builder = session
        .create_broadcast(namespace(&["anon", "room"]), None)
        .unwrap();

    // Act
    let announced = within(builder.announce()).await;

    // Assert
    match announced {
        Err(MoqError::RequestRejected { request, code, .. }) => {
            assert_eq!((request.as_str(), code), ("PUBLISH_NAMESPACE", 0x1));
        }
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_watch_fails_once_and_then_ends() {
    // Arrange
    let relay = RefusingRelay::spawn("mobile-watch", Refusal::Namespaces);
    let session = within(connect(relay.url().to_string(), insecure(None), None))
        .await
        .unwrap();
    let watch = session.watch_broadcasts(namespace(&["anon"]));

    // Act
    let failed = within(watch.next()).await;
    let ended = within(watch.next()).await;

    // Assert
    match failed {
        Err(MoqError::RequestRejected { request, .. }) => {
            assert_eq!(request, "SUBSCRIBE_NAMESPACE");
        }
        other => panic!(
            "unexpected result: {:?}",
            other.map(|event| event.is_some())
        ),
    }
    assert!(matches!(ended, Ok(None)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_of_a_closed_session_ends_without_a_failure() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-watch-closed").await;
    let session = connect_to(&relay).await;
    let watch = session.watch_broadcasts(namespace(&["anon"]));
    session.close().await;

    // Act
    let ended = within(watch.next()).await;

    // Assert
    assert!(matches!(ended, Ok(None)));
}

/// The only test that installs the process-wide log sink.
#[tokio::test(flavor = "multi_thread")]
async fn the_records_of_a_sessions_calls_and_player_carry_its_token() {
    // Arrange
    let logs = set_log_sink(LogLevel::Info, false).unwrap();
    let relay = LocalRelay::spawn("mobile-log-token").await;
    let subscriber_token = signed_token("subscriber", None);
    let player_token = signed_token("player", None);
    let subscriber = connect(
        relay.url().to_string(),
        insecure(Some(&subscriber_token)),
        None,
    )
    .await
    .unwrap();
    let viewer = connect(relay.url().to_string(), insecure(Some(&player_token)), None)
        .await
        .unwrap();

    // Act
    let _ = within(subscriber.subscribe(
        namespace(&["subscriber", "logsubscribe"]),
        "video".into(),
        subscribe_options(),
    ))
    .await;
    let _player = PlayerEngine::open(
        viewer,
        namespace(&["player", "logplayer"]),
        player_options(None),
        1_000_000_000,
    )
    .unwrap();

    // Assert: the SUBSCRIBE of the call, and the one of the player's reader
    let sent = |namespace: &'static str| {
        move |record: &LogRecord| {
            record.json.contains("SUBSCRIBE sent") && record.json.contains(namespace)
        }
    };
    let (mut subscribed, mut played) = (None, None);
    within(async {
        while subscribed.is_none() || played.is_none() {
            let record = logs.next().await.expect("log stream ended");
            if sent("logsubscribe")(&record) {
                subscribed = Some(record.token.clone());
            }
            if sent("logplayer")(&record) {
                played = Some(record.token);
            }
        }
    })
    .await;
    assert_eq!(subscribed, Some(Some(subscriber_token)));
    assert_eq!(played, Some(Some(player_token)));
    logs.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_waits_of_a_media_source_end_with_its_session() {
    // Arrange
    let relay = LocalRelay::spawn("mobile-source-session").await;
    let (publisher, broadcast) = announce(&relay, &namespace(&["anon", "room"])).await;
    let source = broadcast.add_media_source(source_options(None)).unwrap();

    // Act
    within(publisher.close()).await;
    // A change that was pending when the session ended comes first.
    let keyframe = within(async {
        loop {
            if let Err(error) = source.keyframe_request().await {
                return error;
            }
        }
    })
    .await;
    let demand = within(async {
        loop {
            if let Err(error) = source.demand_change().await {
                return error;
            }
        }
    })
    .await;

    // Assert
    assert!(
        matches!(keyframe, MoqError::MediaStopped { .. }),
        "{keyframe:?}"
    );
    assert!(
        matches!(demand, MoqError::MediaStopped { .. }),
        "{demand:?}"
    );
}

#[test]
fn the_debug_form_of_connect_options_hides_the_token() {
    // Arrange
    let options = ConnectOptions {
        token: Some("secret.jwt.value".to_string()),
        certificate_verification: Some(CertificateVerification::System),
    };

    // Act
    let debug = format!("{options:?}");

    // Assert
    assert!(!debug.contains("secret"), "{debug}");
    assert!(debug.contains("System"), "{debug}");
}
