use std::sync::Arc;

use anyhow::{Context, Result};
use broadcast::parse_namespace_path;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, RefreshToken, Session, Subscription,
    TokenKeeper, TrackName, TrackReader,
    fetch::{FetchDataReceiver, FetchOption},
    object::{ContentExists, Location},
    subscribe::{FilterType, SubscribeOption},
};

use crate::token_renewal::TokenRenewal;

/// The token a recording or a replay presents to the relay: the one the
/// caller of the API sent, or the one `bot-dispatcher` signed for the recording.
#[derive(Clone)]
pub(crate) struct ServiceToken {
    /// `None` only with `--insecure-skip-auth` or a `bot-dispatcher` without authorization.
    pub(crate) token: Option<String>,
    /// Without it the relay ends the session when `token` expires.
    pub(crate) renewal: Option<TokenRenewal>,
}

/// The session follows the relay's GOAWAY by itself, so a recording outlives
/// a relay drain.
pub(crate) struct RelayConnection {
    pub(crate) session: Arc<Session>,
    _token_keeper: Option<TokenKeeper>,
}

impl RelayConnection {
    pub(crate) async fn connect(
        url: &str,
        verify_certificate: bool,
        authorization_token: Option<String>,
    ) -> Result<Self> {
        let endpoint = Endpoint::<NATIVE>::create_client(&ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                verify_certificate,
            ),
            authorization_token: authorization_token.map(Into::into),
            ..ClientConfig::default()
        })?;
        tracing::info!(relay = url, "connecting to relay");
        let connecting = endpoint
            .connect(url)
            .await
            .with_context(|| format!("cannot connect to {url}"))?;
        let session = Arc::new(connecting.await?);
        Ok(Self {
            session,
            _token_keeper: None,
        })
    }

    pub(crate) async fn connect_service(
        url: &str,
        verify_certificate: bool,
        token: &ServiceToken,
    ) -> Result<Self> {
        let mut connection = Self::connect(url, verify_certificate, token.token.clone()).await?;
        let (Some(_), Some(renewal)) = (&token.token, token.renewal.clone()) else {
            return Ok(connection);
        };
        let refresh = RefreshToken::new(move |current| {
            let renewal = renewal.clone();
            async move { renewal.next(current).await }
        });
        match TokenKeeper::run(connection.session.clone(), refresh) {
            Ok(keeper) => connection._token_keeper = Some(keeper),
            Err(error) => {
                connection.close().await;
                return Err(error.context("refresh the service token"));
            }
        }
        Ok(connection)
    }

    pub(crate) async fn close(&self) {
        self.session.close().await;
    }
}

/// 2 seconds of video at 30 fps, the time within which the relay passes on
/// only one request for a new group.
const FETCHED_GROUP_OBJECTS: u64 = 60;

pub(crate) struct Track {
    pub(crate) subscription: Subscription,
    pub(crate) reader: TrackReader,
    /// The track name the subscribe function was given.
    pub(crate) name: String,
}

/// Subscribes from the largest object, which continues right after what
/// `fetch_cached` returns. An audio object decodes alone, and a meeting
/// participant who sends the audio as a single stream never starts a new
/// group, so `NextGroupStart` (draft-ietf-moq-transport-14 §9.7) would deliver
/// none of it.
pub(crate) async fn subscribe(session: &Session, namespace: &str, name: &str) -> Result<Track> {
    let option = SubscribeOption {
        filter_type: FilterType::LargestObject,
        ..SubscribeOption::default()
    };
    let mut subscriber = session.subscriber();
    let subscription = subscriber
        .subscribe(
            parse_namespace_path(namespace),
            TrackName::from(name),
            option,
        )
        .await
        .with_context(|| format!("failed to subscribe {namespace}/{name}"))?;
    Ok(Track {
        reader: subscriber.track_reader(&subscription),
        subscription,
        name: name.to_string(),
    })
}

/// Begins a live video recording at the first object of a group: the
/// current group when it began within `FETCHED_GROUP_OBJECTS`, else a new
/// group the publisher is asked to start. See
/// `moqt::Subscriber::subscribe_group_start`.
pub(crate) async fn subscribe_group_start(
    session: &Session,
    namespace: &str,
    name: &str,
) -> Result<Track> {
    let (subscription, reader) = session
        .subscriber()
        .subscribe_group_start(
            parse_namespace_path(namespace),
            TrackName::from(name),
            FETCHED_GROUP_OBJECTS,
            SubscribeOption::default(),
        )
        .await
        .with_context(|| format!("failed to subscribe {namespace}/{name}"))?;
    Ok(Track {
        reader,
        subscription,
        name: name.to_string(),
    })
}

/// A standalone FETCH from the track's first location through the largest
/// object the track's subscription reported (draft-14 §9.16.1: End Location is the last
/// object plus one), so a `LargestObject` subscription continues where it
/// ends. The relay serves what it caches and asks the publisher for the
/// rest. `None` when the subscription reported no content.
pub(crate) async fn fetch_cached(
    session: &Session,
    track: &Track,
) -> Result<Option<FetchDataReceiver>> {
    let subscription = &track.subscription;
    let ContentExists::True { location: largest } = subscription.content_exists() else {
        return Ok(None);
    };
    let mut subscriber = session.subscriber();
    let handle = subscriber
        .fetch(
            subscription.track_namespace().clone(),
            subscription.track_name().clone(),
            Location {
                group_id: 0,
                object_id: 0,
            },
            Location {
                group_id: largest.group_id,
                object_id: largest.object_id + 1,
            },
            FetchOption::default(),
        )
        .await?;
    Ok(Some(subscriber.accept_fetch_receiver(&handle).await?))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use moqt::publish::{GroupBoundary, OutgoingObject, Retention};

    use super::*;
    use crate::test_support::FakePublisher;

    const NAMESPACE: &str = "anon/room/alice";
    const AUDIO: &str = "audio_64kbps";

    #[tokio::test]
    async fn an_audio_subscription_continues_the_group_the_publisher_keeps_open() {
        // Arrange: like a single-stream audio track, the publisher never starts a second group
        let mut publisher = FakePublisher::spawn();
        let origin = publisher.origin.clone();
        let (track_namespace, track_name) =
            (parse_namespace_path(NAMESPACE), TrackName::from(AUDIO));
        origin
            .ensure_track(&track_namespace, &track_name, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let write = |group, payload| {
            origin.write(
                &track_namespace,
                &track_name,
                OutgoingObject::plain(group, Bytes::from_static(payload)),
            )
        };
        write(GroupBoundary::Next, b"o0").await.unwrap();
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();

        // Act
        let mut track = subscribe(&connection.session, NAMESPACE, AUDIO)
            .await
            .unwrap();
        assert_eq!(publisher.served.recv().await.as_deref(), Some(AUDIO));
        write(GroupBoundary::Within, b"o1").await.unwrap();
        let object = tokio::time::timeout(Duration::from_secs(5), track.reader.next_object())
            .await
            .expect("no audio object arrived")
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!((object.group_id, object.object_id), (0, 1));
        assert_eq!(object.payload, &b"o1"[..]);
        connection.close().await;
    }
}
