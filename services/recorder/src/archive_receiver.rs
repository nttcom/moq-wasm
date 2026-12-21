use std::task::{Context, Poll};

use anyhow::Result;
use broadcast::parse_namespace_path;
use moqt::{
    RequestErrorCode, RequestFailure, Session, Subscriber, Subscription, TrackName,
    executor::{self, AbortOnDrop},
    fetch::{Fetch, FetchOption},
    object::ContentExists,
    object::{Object, ObjectStatus, Subgroup, SubgroupStart, TrackData},
    subscribe::{FilterType, SubscribeOption},
};
use secure_objects::KeyId;
use tokio::{sync::mpsc, task::JoinSet};

pub(crate) const E2EE_RECORDING_UNSUPPORTED: &str =
    "broadcast is end-to-end encrypted; server-side recording is unsupported";

/// Returns the Key ID of an encrypted catalog object, whose payload is not
/// plaintext MSF JSON.
fn encrypted_catalog_key_id(event: &Event) -> Option<KeyId> {
    let Event::Object(object) = event else {
        return None;
    };
    if object.status != ObjectStatus::Normal || object.payload.is_empty() {
        return None;
    }
    let key_id = secure_objects::key_id(&object.extension_headers).ok()?;
    msf::Catalog::parse(&object.payload)
        .is_err()
        .then_some(key_id)
}

#[derive(Clone)]
pub(crate) enum Event {
    Header(SubgroupStart),
    Object(Object),
    End { group_id: u64, subgroup_id: u64 },
}

pub(crate) struct ArchiveTrack {
    _task: Option<AbortOnDrop>,
    live: Option<(Subscription, Subscriber)>,
    pub(crate) name: String,
    receiver: mpsc::Receiver<Result<Event>>,
}

/// Whether a subscription starts with a joining FETCH of the current group.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurrentGroup {
    Skipped,
    /// A failed FETCH, other than one with nothing cached, fails the track.
    Required,
    /// A failed FETCH leaves the live subscription running.
    Optional,
}

impl ArchiveTrack {
    pub(crate) async fn subscribe(
        session: &Session,
        namespace: &str,
        name: &str,
        filter_type: FilterType,
        current_group: CurrentGroup,
    ) -> Result<Self, RequestFailure> {
        let mut subscriber = session.subscriber();
        let unsubscriber = session.subscriber();
        let subscription = subscriber
            .subscribe(
                parse_namespace_path(namespace),
                TrackName::from(name),
                SubscribeOption {
                    filter_type,
                    // A track with long groups starts one when asked
                    // (draft-18 §5.1.3.1).
                    new_group_request: (filter_type == FilterType::NextGroupStart).then_some(0),
                    ..SubscribeOption::default()
                },
            )
            .await?;
        let (sender, receiver) = mpsc::channel(64);
        let task_subscription = subscription.clone();
        let task = executor::spawn("recorder-archive-track", async move {
            if current_group != CurrentGroup::Skipped
                && task_subscription.content_exists() != ContentExists::False
            {
                let fetched = async {
                    let handle = match subscriber
                        .fetch_relative_joining(&task_subscription, 0, FetchOption::default())
                        .await
                    {
                        Ok(handle) => handle,
                        Err(error) if nothing_cached(&error) => {
                            tracing::debug!(
                                track_namespace = %task_subscription.track_namespace(),
                                track_name = %task_subscription.track_name(),
                                "no cached objects for the current group; continuing live"
                            );
                            return anyhow::Ok(());
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let mut receiver = subscriber.accept_fetch_receiver(&handle).await?;
                    loop {
                        match receiver.receive().await? {
                            Fetch::Object(object) => {
                                if sender.send(Ok(Event::Object(object))).await.is_err() {
                                    break;
                                }
                            }
                            Fetch::UnknownRange { .. } => {}
                            Fetch::End => break,
                        }
                    }
                    anyhow::Ok(())
                }
                .await;
                if let Err(error) = fetched {
                    if current_group == CurrentGroup::Required {
                        let _ = sender.send(Err(error)).await;
                        return;
                    }
                    tracing::debug!(%error, "joining FETCH of the current group failed; continuing live");
                }
            }
            let data = match subscriber.accept_data_receiver(&task_subscription).await {
                Ok(data) => data,
                Err(error) => {
                    let _ = sender.send(Err(error)).await;
                    return;
                }
            };
            let mut data = data;
            let mut streams = JoinSet::new();
            loop {
                tokio::select! {
                    received = data.next() => match received {
                        Ok(Some(TrackData::Datagram(object))) => {
                            if sender.send(Ok(Event::Object(object))).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(TrackData::Subgroup(mut stream))) => {
                            let sender = sender.clone();
                            streams.spawn(async move {
                                let mut started = None;
                                loop {
                                    match stream.receive().await {
                                        Ok(Some(Subgroup::Header(header))) => {
                                            started = Some((header.group_id, header.subgroup_id));
                                            if sender.send(Ok(Event::Header(header))).await.is_err() { break }
                                        },
                                        Ok(Some(Subgroup::Object(object))) => if sender.send(Ok(Event::Object(object))).await.is_err() { break },
                                        Ok(None) => {
                                            if let Some((group_id, subgroup_id)) = started {
                                                let _ = sender.send(Ok(Event::End { group_id, subgroup_id })).await;
                                            }
                                            break
                                        },
                                        Err(error) => { tracing::debug!(%error, "subgroup stream failed; the track goes on"); break; }
                                    }
                                }
                            });
                        }
                        Ok(None) => break,
                        Err(error) => { let _ = sender.send(Err(error.into())).await; break; }
                    },
                    Some(result) = streams.join_next(), if !streams.is_empty() => if let Err(error) = result { let _ = sender.send(Err(error.into())).await; break; },
                }
            }
            while let Some(result) = streams.join_next().await {
                if let Err(error) = result {
                    let _ = sender.send(Err(error.into())).await;
                }
            }
        });
        Ok(Self {
            _task: Some(task.abort_on_drop()),
            live: Some((subscription, unsubscriber)),
            name: name.to_owned(),
            receiver,
        })
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Event>> {
        self.receiver.recv().await.transpose()
    }

    pub(crate) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Event>>> {
        self.receiver.poll_recv(cx).map(Option::transpose)
    }

    pub(crate) async fn close(mut self) {
        drop(self._task.take());
        if let Some(live) = self.live.take() {
            unsubscribe(&self.name, live).await;
        }
    }
}

impl Drop for ArchiveTrack {
    fn drop(&mut self) {
        drop(self._task.take());
        if let Some(live) = self.live.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let name = self.name.clone();
            runtime.spawn(async move { unsubscribe(&name, live).await });
        }
    }
}

async fn unsubscribe(track_name: &str, (subscription, subscriber): (Subscription, Subscriber)) {
    if let Err(error) = subscriber.unsubscribe(&subscription).await {
        tracing::debug!(%track_name, %error, "could not unsubscribe track");
    }
}

pub(crate) struct CatalogFeed {
    readers: mpsc::UnboundedSender<mpsc::UnboundedSender<Result<Event, String>>>,
    _task: AbortOnDrop,
}

impl CatalogFeed {
    pub(crate) async fn subscribe(
        session: &Session,
        namespace: &str,
        current_group: CurrentGroup,
    ) -> Result<Self, RequestFailure> {
        let track = ArchiveTrack::subscribe(
            session,
            namespace,
            "catalog",
            FilterType::LargestObject,
            current_group,
        )
        .await?;
        let track_namespace = namespace.to_owned();
        let (readers, mut new_readers) =
            mpsc::unbounded_channel::<mpsc::UnboundedSender<Result<Event, String>>>();
        let task = executor::spawn("recorder-archive-catalog", async move {
            let mut track = track;
            let mut latest: Option<Event> = None;
            let mut readers: Vec<mpsc::UnboundedSender<Result<Event, String>>> = Vec::new();
            let mut open = true;
            let mut failure: Option<String> = None;
            loop {
                tokio::select! {
                    // Queued readers are registered before queued events are handled.
                    biased;
                    reader = new_readers.recv() => match reader {
                        Some(reader) => {
                            if let Some(latest) = &latest {
                                let _ = reader.send(Ok(latest.clone()));
                            }
                            if let Some(failure) = &failure {
                                let _ = reader.send(Err(failure.clone()));
                            }
                            if open {
                                readers.push(reader);
                            }
                        }
                        None => break,
                    },
                    item = track.next(), if open => match item {
                        Ok(Some(event)) => {
                            if let Some(key_id) = encrypted_catalog_key_id(&event) {
                                tracing::warn!(
                                    track_namespace = %track_namespace,
                                    key_id = key_id.get(),
                                    "broadcast is end-to-end encrypted; server-side recording is unsupported"
                                );
                                open = false;
                                let message = E2EE_RECORDING_UNSUPPORTED.to_string();
                                for reader in readers.drain(..) {
                                    let _ = reader.send(Err(message.clone()));
                                }
                                failure = Some(message);
                                continue;
                            }
                            if matches!(&event, Event::Object(object) if !object.payload.is_empty()) {
                                latest = Some(event.clone());
                            }
                            readers.retain(|reader| reader.send(Ok(event.clone())).is_ok());
                        }
                        Ok(None) => {
                            open = false;
                            readers.clear();
                        }
                        Err(error) => {
                            open = false;
                            let message = format!("{error:#}");
                            for reader in readers.drain(..) {
                                let _ = reader.send(Err(message.clone()));
                            }
                            failure = Some(message);
                        }
                    },
                }
            }
        });
        Ok(Self {
            readers,
            _task: task.abort_on_drop(),
        })
    }

    pub(crate) fn reader(&self) -> Result<CatalogStream> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.readers
            .send(sender)
            .map_err(|_| anyhow::anyhow!("catalog subscription ended"))?;
        Ok(CatalogStream { receiver })
    }
}

pub(crate) struct CatalogStream {
    receiver: mpsc::UnboundedReceiver<Result<Event, String>>,
}

impl CatalogStream {
    pub(crate) async fn next(&mut self) -> Result<Option<Event>> {
        match self.receiver.recv().await {
            Some(Ok(event)) => Ok(Some(event)),
            Some(Err(message)) => Err(anyhow::anyhow!(message)),
            None => Ok(None),
        }
    }
}

/// Whether a FETCH rejection means the range held no cached objects; draft-18
/// carries it as `InvalidRange`.
fn nothing_cached(error: &RequestFailure) -> bool {
    matches!(
        error,
        RequestFailure::Rejected {
            code: RequestErrorCode::NoObjects | RequestErrorCode::InvalidRange,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use moqt::{
        object::{ExtensionHeaders, ForwardingPreference, Location, ObjectStatus},
        publish::{GroupBoundary, OutgoingObject, Retention},
    };
    use std::time::Duration;

    use super::*;
    use crate::{
        relay::RelayConnection,
        test_support::{
            FakePublisher, datagram_publisher, gated_fetch_publisher, reset_stream_publisher,
        },
    };

    async fn next_payload(stream: &mut CatalogStream) -> Option<Bytes> {
        let event = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()?;
        match event {
            Event::Object(object) => Some(object.payload),
            Event::Header(_) | Event::End { .. } => Some(Bytes::new()),
        }
    }

    #[tokio::test]
    async fn a_reader_opened_after_the_catalog_ended_gets_the_latest_catalog() {
        // Arrange
        let publisher = FakePublisher::spawn();
        let (namespace, name) = (
            parse_namespace_path("anon/test"),
            TrackName::from("catalog"),
        );
        publisher
            .origin
            .ensure_track(&namespace, &name, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, "anon/test", CurrentGroup::Required)
            .await
            .unwrap();
        let mut first = feed.reader().unwrap();
        let catalog = OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"catalog"));
        publisher
            .origin
            .write(&namespace, &name, catalog)
            .await
            .unwrap();
        while next_payload(&mut first).await.as_deref() != Some(&b"catalog"[..]) {}
        publisher.origin.end_track(&namespace, &name).await.unwrap();
        while next_payload(&mut first).await.is_some() {}

        // Act
        let mut late = feed.reader().unwrap();

        // Assert
        assert_eq!(
            next_payload(&mut late).await.as_deref(),
            Some(&b"catalog"[..])
        );
        assert_eq!(next_payload(&mut late).await, None);
    }

    #[tokio::test]
    async fn a_status_object_does_not_replace_the_latest_catalog() {
        // Arrange
        let object = |object_id, status, payload| Object {
            location: Location {
                group_id: 7,
                object_id,
            },
            forwarding: ForwardingPreference::Datagram,
            publisher_priority: 42,
            status,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from_static(payload),
            ends_group: false,
        };
        let url = datagram_publisher(vec![
            object(0, ObjectStatus::Normal, b"catalog"),
            object(1, ObjectStatus::EndOfGroup, b""),
        ]);
        let connection = RelayConnection::connect(&url, false, None).await.unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, "anon/test", CurrentGroup::Required)
            .await
            .unwrap();
        let mut first = feed.reader().unwrap();
        while next_payload(&mut first).await != Some(Bytes::new()) {}

        // Act
        let mut late = feed.reader().unwrap();

        // Assert
        assert_eq!(
            next_payload(&mut late).await.as_deref(),
            Some(&b"catalog"[..])
        );
    }

    #[tokio::test]
    async fn receives_datagrams_and_empty_status_objects_without_losing_fields() {
        // Arrange
        let mut headers = ExtensionHeaders::default();
        headers.push_immutable_extension(Bytes::from_static(&[0x02, 0x05, 0x0D, 0x02, b'a', b'b']));
        let first = Object {
            location: Location {
                group_id: 7,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Datagram,
            publisher_priority: 42,
            status: ObjectStatus::Normal,
            extension_headers: headers,
            payload: Bytes::from_static(b"payload"),
            ends_group: false,
        };
        let last = Object {
            location: Location {
                group_id: 7,
                object_id: 1,
            },
            forwarding: ForwardingPreference::Datagram,
            publisher_priority: 42,
            status: ObjectStatus::EndOfGroup,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
            ends_group: false,
        };
        let url = datagram_publisher(vec![first.clone(), last.clone()]);
        let connection = RelayConnection::connect(&url, false, None).await.unwrap();

        // Act
        let mut track = ArchiveTrack::subscribe(
            &connection.session,
            "anon/test",
            "video",
            FilterType::LargestObject,
            CurrentGroup::Skipped,
        )
        .await
        .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut objects = Vec::new();
            for _ in 0..2 {
                if let Some(Event::Object(object)) = track.next().await.unwrap() {
                    objects.push(object);
                }
            }
            objects
        })
        .await
        .unwrap();

        // Assert
        assert_eq!(received, [first, last]);
        connection.close().await;
    }

    fn subgroup_object(group_id: u64, payload: &'static [u8]) -> Object {
        Object {
            location: Location {
                group_id,
                object_id: 0,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 0,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from_static(payload),
            ends_group: false,
        }
    }

    #[tokio::test]
    async fn a_reset_subgroup_stream_is_skipped_and_the_next_group_is_received() {
        // Arrange
        let (url, proceed) =
            reset_stream_publisher(subgroup_object(0, b"g0"), subgroup_object(1, b"g1"));
        let connection = RelayConnection::connect(&url, false, None).await.unwrap();
        let mut track = ArchiveTrack::subscribe(
            &connection.session,
            "anon/test",
            "video",
            FilterType::LargestObject,
            CurrentGroup::Skipped,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(track.next().await.unwrap(), Some(Event::Object(_))) {}
        })
        .await
        .unwrap();

        // Act
        proceed.send(()).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Event::End { group_id, .. } = track.next().await.unwrap().unwrap() {
                    break group_id;
                }
            }
        })
        .await
        .unwrap();

        // Assert: the reset group 0 neither fails the track nor ends a subgroup
        assert_eq!(ended, 1);
        connection.close().await;
    }

    async fn unsubscribes_after(leave: impl AsyncFnOnce(ArchiveTrack)) -> bool {
        let publisher = FakePublisher::spawn();
        let namespace = parse_namespace_path("anon/test");
        let name = TrackName::from("video");
        publisher
            .origin
            .ensure_track(&namespace, &name, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let mut subscribed = publisher.origin.subscribed(&namespace, &name).await;
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let track = ArchiveTrack::subscribe(
            &connection.session,
            "anon/test",
            "video",
            FilterType::LargestObject,
            CurrentGroup::Skipped,
        )
        .await
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            subscribed.wait_for(|subscribed| *subscribed),
        )
        .await
        .unwrap()
        .unwrap();
        leave(track).await;
        let unsubscribed = tokio::time::timeout(
            Duration::from_secs(5),
            subscribed.wait_for(|subscribed| !subscribed),
        )
        .await
        .is_ok_and(|waited| waited.is_ok());
        connection.close().await;
        unsubscribed
    }

    #[tokio::test]
    async fn a_closed_track_is_unsubscribed() {
        // Act / Assert
        assert!(unsubscribes_after(ArchiveTrack::close).await);
    }

    #[tokio::test]
    async fn a_dropped_track_is_unsubscribed() {
        // Act / Assert
        assert!(unsubscribes_after(async |track| drop(track)).await);
    }

    #[test]
    fn only_a_missing_cache_range_is_not_a_failure() {
        // Arrange
        let rejected = |code| RequestFailure::Rejected {
            request_id: 1,
            code,
            reason: String::new(),
        };

        // Act / Assert
        assert!(nothing_cached(&rejected(RequestErrorCode::NoObjects)));
        assert!(nothing_cached(&rejected(RequestErrorCode::InvalidRange)));
        assert!(!nothing_cached(&rejected(RequestErrorCode::Unauthorized)));
        assert!(!nothing_cached(&RequestFailure::Timeout));
    }

    #[tokio::test]
    async fn an_object_replaced_before_the_fetch_leaves_the_live_subscription_running() {
        // Arrange: a NewestOnly track replaces the object SUBSCRIBE_OK named as largest before the joining FETCH is served
        let mut publisher = gated_fetch_publisher(
            "anon/test",
            "catalog",
            Retention::NewestOnly,
            OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"first")),
        )
        .await;
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let mut track = ArchiveTrack::subscribe(
            &connection.session,
            "anon/test",
            "catalog",
            FilterType::LargestObject,
            CurrentGroup::Required,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut publisher.fetch_held)
            .await
            .unwrap()
            .unwrap();
        publisher
            .origin
            .write(
                &parse_namespace_path("anon/test"),
                &TrackName::from("catalog"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"second")),
            )
            .await
            .unwrap();

        // Act: the origin answers the joining FETCH with NoObjects after the replacement
        publisher.release_fetch.send(None).unwrap();
        let object = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match track.next().await {
                    Ok(Some(Event::Object(object))) => break object,
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("the live subscription ended after the failed FETCH"),
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .unwrap();

        // Assert: the failed FETCH leaves a gap, and the live subscription delivers the newer object
        assert_eq!(object.payload, &b"second"[..]);
        connection.close().await;
    }

    #[tokio::test]
    async fn a_fetch_rejected_for_another_reason_fails_the_track() {
        // Arrange
        let mut publisher = gated_fetch_publisher(
            "anon/test",
            "catalog",
            Retention::NewestOnly,
            OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"first")),
        )
        .await;
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let mut track = ArchiveTrack::subscribe(
            &connection.session,
            "anon/test",
            "catalog",
            FilterType::LargestObject,
            CurrentGroup::Required,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut publisher.fetch_held)
            .await
            .unwrap()
            .unwrap();
        publisher
            .origin
            .end_track(
                &parse_namespace_path("anon/test"),
                &TrackName::from("catalog"),
            )
            .await
            .unwrap();

        // Act: the ended track's subscription is gone, so the FETCH is rejected as invalid
        publisher.release_fetch.send(None).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), track.next())
            .await
            .unwrap();

        // Assert
        let Err(error) = event else {
            panic!("a track event arrived after a fatal FETCH rejection");
        };
        assert!(matches!(
            error.downcast_ref::<RequestFailure>(),
            Some(RequestFailure::Rejected {
                code: moqt::RequestErrorCode::InvalidJoiningRequestId,
                ..
            })
        ));
        connection.close().await;
    }

    #[tokio::test]
    async fn an_optional_current_group_that_cannot_be_fetched_leaves_the_catalog_running() {
        // Arrange
        let mut publisher = gated_fetch_publisher(
            "anon/test",
            "catalog",
            Retention::NewestOnly,
            OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"first")),
        )
        .await;
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, "anon/test", CurrentGroup::Optional)
            .await
            .unwrap();
        let mut reader = feed.reader().unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut publisher.fetch_held)
            .await
            .unwrap()
            .unwrap();

        // Act
        publisher
            .release_fetch
            .send(Some(RequestErrorCode::InternalError))
            .unwrap();
        publisher
            .origin
            .write(
                &parse_namespace_path("anon/test"),
                &TrackName::from("catalog"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"second")),
            )
            .await
            .unwrap();
        let mut payload = next_payload(&mut reader).await;
        while payload.as_deref() == Some(b"") {
            payload = next_payload(&mut reader).await;
        }

        // Assert
        assert_eq!(payload.as_deref(), Some(&b"second"[..]));
        connection.close().await;
    }

    #[tokio::test]
    async fn an_encrypted_catalog_fails_the_feed_with_a_clear_error() {
        // Arrange
        let object = crate::test_support::protected_catalog_object("anon/test");
        let url = datagram_publisher(vec![object]);
        let connection = RelayConnection::connect(&url, false, None).await.unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, "anon/test", CurrentGroup::Required)
            .await
            .unwrap();
        let mut reader = feed.reader().unwrap();

        // Act
        let result = tokio::time::timeout(Duration::from_secs(5), reader.next())
            .await
            .expect("the encrypted catalog did not fail the feed");

        // Assert
        let Err(error) = result else {
            panic!("the encrypted catalog was delivered");
        };
        assert_eq!(format!("{error:#}"), E2EE_RECORDING_UNSUPPORTED);
        connection.close().await;
    }
}
