//! The bound on the requests a draft-14 peer may have open at once.

use bytes::BytesMut;
use std::time::Duration;

use super::{ControlChannel, PeerRequest, PeerRequests};
use crate::{
    DEFAULT_MAX_CONCURRENT_BIDI_STREAMS, RequestErrorCode, Session, SessionEvent, TrackName,
    TrackNamespace,
    fetch::{FetchHandler, FetchOption},
    modules::{
        moqt::{
            control_plane::{
                control_messages::{
                    control_message_type::ControlMessageType, messages::unsubscribe::Unsubscribe,
                },
                error_codes::DataStreamResetCode,
                handler::{publish_handler::PublishHandler, subscribe_handler::SubscribeHandler},
            },
            data_plane::stream::fetch_data_sender::FetchDataSender,
            domains::{
                connection::{LogicalRequestId, WireRequestId},
                subscription::Subscription,
            },
            version::Version,
        },
        test_support::{
            DISCONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, connected_sessions, next_event,
            object_with_extensions, within,
        },
        transport::transport_send_stream::{MockTransportSendStream, TransportSendError},
    },
    namespace::NamespaceInterest,
    object::{ContentExists, Location},
    publish::{PublishDoneCode, PublishOption},
    subscribe::{FilterType, SubscribeOption},
};

const ALLOWED: u64 = 4;
/// The Request IDs of `ALLOWED` requests.
const WINDOW: u64 = 2 * ALLOWED;

macro_rules! next_matching {
    ($session:expr, $pattern:pat) => {
        while !matches!(next_event($session).await, $pattern) {}
    };
    ($session:expr, $pattern:pat => $value:expr) => {
        loop {
            if let $pattern = next_event($session).await {
                break $value;
            }
        }
    };
}

fn with_channel<T>(session: &Session, f: impl FnOnce(&ControlChannel) -> T) -> T {
    f(ControlChannel::of(
        &session.publisher().session.connection(),
    ))
}

/// A draft-14 session pair whose server lets the client have `ALLOWED`
/// requests open.
async fn bounded_sessions(name: &str) -> (Session, Session) {
    let (client, server) = connected_sessions(name, Version::Draft14).await;
    let connection = server.publisher().session.connection();
    let channel = ControlChannel::of(&connection);
    *channel.peer_requests() = PeerRequests::new(0, WINDOW, ALLOWED);
    *channel.max_request_id_sent.lock().await = WINDOW;
    with_channel(&client, |channel| {
        channel.peer_request_id_limit.send_replace(WINDOW)
    });
    (client, server)
}

/// Writes a message the client's session keeps no record of.
async fn send(
    client: &Session,
    message_type: ControlMessageType,
    payload: anyhow::Result<BytesMut>,
) {
    let connection = client.publisher().session.connection();
    ControlChannel::of(&connection)
        .send_stream
        .send(message_type, payload.unwrap())
        .await
        .unwrap();
}

async fn send_track_status(client: &Session, request_id: u64) {
    let track_status = super::tests::track_status(request_id).encode();
    send(client, ControlMessageType::TrackStatus, track_status).await;
}

#[tokio::test]
async fn a_request_beyond_the_allowed_open_ones_is_refused_and_leaves_a_spare_request_id() {
    // Arrange
    let mut rounds = Rounds::new(End::SubscribeUnsubscribed).await;
    let mut open = Vec::new();
    for round in 0..ALLOWED {
        open.push(rounds.subscribed(round).await);
    }
    let mut limit = with_channel(&rounds.client, |channel| {
        channel.peer_request_id_limit.subscribe()
    });

    // Act: one more request, on the spare Request ID
    let refused = within(rounds.client.subscriber().track_status(
        namespace(ALLOWED),
        track(ALLOWED),
        vec![],
    ))
    .await;
    let raised = within(limit.wait_for(|limit| *limit == WINDOW + 4))
        .await
        .map(|limit| *limit);

    // Assert: the session stays, and another spare Request ID is offered
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(raised.ok(), Some(WINDOW + 4));
    let open_requests = with_channel(&rounds.server, |channel| {
        channel.peer_requests().open().len()
    });
    assert_eq!(open_requests, ALLOWED as usize);
}

#[tokio::test]
async fn request_id_at_the_spare_one_past_the_maximum_closes_the_session() {
    // Arrange
    let (client, server) = bounded_sessions("open-requests-past-spare").await;
    let mut open = Vec::new();
    for request_id in (0..WINDOW).step_by(2) {
        send_track_status(&client, request_id).await;
        open.push(next_matching!(&server, SessionEvent::TrackStatus(handler) => handler));
    }

    // Act
    send_track_status(&client, WINDOW + 2).await;
    let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed())
        .await
        .unwrap();

    // Assert: 0x7 is TOO_MANY_REQUESTS
    assert_eq!(close.code, Some(0x7));
}

#[tokio::test]
async fn a_subscription_can_be_updated_while_the_allowed_requests_are_open() {
    // Arrange
    let mut rounds = Rounds::new(End::SubscribeUpdate).await;
    let mut open = Vec::new();
    for round in 1..ALLOWED {
        open.push(rounds.subscribed(round).await);
    }

    // Act / Assert: each update uses the spare Request ID, and another is offered
    for round in 0..3 {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, rounds.run(End::SubscribeUpdate, round))
            .await
            .expect("a SUBSCRIBE_UPDATE has a Request ID");
    }
}

#[tokio::test]
async fn ending_an_open_request_raises_the_limit_again() {
    // Arrange
    let (client, server) = bounded_sessions("open-requests-one-ends").await;
    let mut open = Vec::new();
    for request_id in (0..WINDOW).step_by(2) {
        let subscribe = super::tests::track_status(request_id).encode();
        send(&client, ControlMessageType::Subscribe, subscribe).await;
        open.push(next_matching!(&server, SessionEvent::Subscribe(handler) => handler));
    }
    let mut limit = with_channel(&client, |channel| channel.peer_request_id_limit.subscribe());

    // Act
    let unsubscribe = Unsubscribe { request_id: 0 }.encode();
    send(&client, ControlMessageType::UnSubscribe, unsubscribe).await;
    let raised = within(limit.wait_for(|limit| *limit > WINDOW))
        .await
        .map(|limit| *limit);

    // Assert
    assert_eq!(raised.ok(), Some(WINDOW + 2));
}

#[test]
fn the_requests_setup_offers_are_accepted_past_a_smaller_bound() {
    // Arrange: SETUP offers four requests, the bound is one
    let mut peer = PeerRequests::new(0, 8, 1);

    // Act
    let refused = [0, 2, 4, 6, 8].map(|request_id| {
        peer.accept(WireRequestId::new(request_id), Some(PeerRequest::Fetch))
            .is_ok_and(|refused| refused.is_some())
    });

    // Assert
    assert_eq!(refused, [false, false, false, false, true]);
    assert_eq!(peer.open().len(), 4);
}

#[tokio::test]
async fn a_client_accepts_more_requests_than_its_server_may_keep_open() {
    // Arrange
    const ANNOUNCED: u64 = DEFAULT_MAX_CONCURRENT_BIDI_STREAMS as u64 + 100;
    let (client, server) = connected_sessions("open-requests-of-a-server", Version::Draft14).await;
    let publisher = server.publisher();

    // Act: every PUBLISH_NAMESPACE stays open
    for round in 0..ANNOUNCED {
        let (published, ()) = tokio::join!(publisher.publish_namespace(namespace(round)), async {
            let handler =
                next_matching!(&client, SessionEvent::PublishNamespace(handler) => handler);
            handler.ok().await.unwrap();
        });
        published.unwrap();
    }
    let subscriber = client.subscriber();
    let (answered, ()) = tokio::join!(
        within(subscriber.track_status(namespace(0), track(0), vec![])),
        async {
            let handler = next_matching!(&server, SessionEvent::TrackStatus(handler) => handler);
            handler
                .ok(Duration::ZERO, ContentExists::False, Default::default())
                .await
                .unwrap();
        }
    );

    // Assert
    assert!(answered.is_ok(), "{answered:?}");
}

/// One way a request of the peer's ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    SubscribeRefused,
    SubscribeUnhandled,
    SubscribeUnsubscribed,
    SubscribePublishDone,
    SubscribeDuplicate,
    SubscribeUpdate,
    PublishRefused,
    PublishUnhandled,
    PublishDone,
    PublishUnsubscribed,
    TrackStatusOk,
    TrackStatusRefused,
    TrackStatusUnhandled,
    FetchRefused,
    FetchUnhandled,
    FetchCancelled,
    FetchClosed,
    FetchReset,
    FetchDropped,
    FetchStopped,
    FetchHeaderNotSent,
    FetchNotClosed,
    FetchNotReset,
    PublishNamespaceRefused,
    PublishNamespaceUnhandled,
    PublishNamespaceDone,
    PublishNamespaceCancel,
    SubscribeNamespaceRefused,
    SubscribeNamespaceUnhandled,
    SubscribeNamespaceUnsubscribed,
}

struct Rounds {
    client: Session,
    server: Session,
    /// What the application keeps after its request ended.
    subscribe_handlers: Vec<SubscribeHandler>,
    publish_handlers: Vec<PublishHandler>,
    fetch_handlers: Vec<FetchHandler>,
    fetch_senders: Vec<FetchDataSender>,
    updated: Option<Subscription>,
}

fn namespace(round: u64) -> TrackNamespace {
    TrackNamespace::from([format!("ns{round}")])
}

fn track(round: u64) -> TrackName {
    TrackName::from(format!("track{round}"))
}

fn location(group_id: u64) -> Location {
    Location {
        group_id,
        object_id: 0,
    }
}

async fn refuse<E: std::fmt::Debug>(refused: impl Future<Output = Result<(), E>>) {
    refused.await.unwrap();
}

impl Rounds {
    async fn new(end: End) -> Self {
        let (client, server) = bounded_sessions(&format!("open-requests-{end:?}")).await;
        let mut rounds = Self {
            client,
            server,
            subscribe_handlers: Vec::new(),
            publish_handlers: Vec::new(),
            fetch_handlers: Vec::new(),
            fetch_senders: Vec::new(),
            updated: None,
        };
        match end {
            End::SubscribeDuplicate => {
                let publisher = rounds.server.publisher();
                let (published, handler) = tokio::join!(
                    publisher.publish(namespace(0), track(0), PublishOption::default()),
                    async {
                        let handler = next_matching!(&rounds.client, SessionEvent::Publish(handler) => handler);
                        handler
                            .ok(128, FilterType::LargestObject, true)
                            .await
                            .unwrap();
                        handler
                    }
                );
                published.unwrap();
                rounds.publish_handlers.push(handler);
            }
            End::SubscribeUpdate => {
                let (subscription, _) = rounds.subscribed(0).await;
                rounds.updated = Some(subscription);
            }
            _ => {}
        }
        rounds
    }

    /// The client's SUBSCRIBE, accepted: its subscription and the server's.
    async fn subscribed(&mut self, round: u64) -> (Subscription, Subscription) {
        let mut subscriber = self.client.subscriber();
        let (subscription, served) = tokio::join!(
            subscriber.subscribe(namespace(round), track(round), SubscribeOption::default()),
            async {
                let handler =
                    next_matching!(&self.server, SessionEvent::Subscribe(handler) => handler);
                let alias = handler
                    .ok(Duration::ZERO, ContentExists::False)
                    .await
                    .unwrap();
                handler.into_subscription(alias)
            }
        );
        (subscription.unwrap(), served)
    }

    async fn subscribe_answered_with_an_error(&mut self, round: u64, end: End) {
        let mut subscriber = self.client.subscriber();
        let subscribe =
            subscriber.subscribe(namespace(round), track(round), SubscribeOption::default());
        let answer = async {
            let handler = next_matching!(&self.server, SessionEvent::Subscribe(handler) => handler);
            if end == End::SubscribeRefused {
                refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                self.subscribe_handlers.push(handler);
            }
        };
        let (refused, ()) = tokio::join!(subscribe, answer);
        assert!(refused.is_err(), "{refused:?}");
    }

    async fn publish(&mut self, round: u64, end: End) {
        let publisher = self.client.publisher();
        let publish = publisher.publish(namespace(round), track(round), PublishOption::default());
        let answer = async {
            let handler = next_matching!(&self.server, SessionEvent::Publish(handler) => handler);
            match end {
                End::PublishRefused => {
                    refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                    self.publish_handlers.push(handler);
                    None
                }
                End::PublishUnhandled => None,
                _ => {
                    let subscription = handler
                        .ok(128, FilterType::LargestObject, true)
                        .await
                        .unwrap();
                    self.publish_handlers.push(handler);
                    Some(subscription)
                }
            }
        };
        let (published, served) = tokio::join!(publish, answer);
        match served {
            None => assert!(published.is_err(), "{published:?}"),
            Some(served) if end == End::PublishUnsubscribed => {
                self.server.subscriber().unsubscribe(&served).await.unwrap();
            }
            Some(_) => {
                publisher
                    .publish_done(
                        &published.unwrap(),
                        PublishDoneCode::TrackEnded,
                        0,
                        String::new(),
                    )
                    .await
                    .unwrap();
            }
        }
    }

    async fn track_status(&mut self, round: u64, end: End) {
        let subscriber = self.client.subscriber();
        let request = subscriber.track_status(namespace(round), track(round), vec![]);
        let answer = async {
            let handler =
                next_matching!(&self.server, SessionEvent::TrackStatus(handler) => handler);
            match end {
                End::TrackStatusOk => {
                    handler
                        .ok(Duration::ZERO, ContentExists::False, Default::default())
                        .await
                        .unwrap();
                }
                End::TrackStatusRefused => {
                    refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                }
                _ => {}
            }
        };
        let (answered, ()) = tokio::join!(request, answer);
        assert_eq!(answered.is_ok(), end == End::TrackStatusOk, "{answered:?}");
    }

    async fn fetch(&mut self, round: u64, end: End) {
        let mut subscriber = self.client.subscriber();
        let request = subscriber.fetch(
            namespace(round),
            track(round),
            location(0),
            location(2),
            FetchOption::default(),
        );
        let answer = async {
            let handler = next_matching!(&self.server, SessionEvent::Fetch(handler) => handler);
            match end {
                End::FetchRefused => {
                    refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                    self.fetch_handlers.push(handler);
                    None
                }
                End::FetchUnhandled => None,
                _ => {
                    handler.ok(false, location(2)).await.unwrap();
                    Some(handler)
                }
            }
        };
        let (fetch, handler) = tokio::join!(request, answer);
        let Some(handler) = handler else {
            assert!(fetch.is_err(), "{:?}", fetch.err());
            return;
        };
        let fetch = fetch.unwrap();
        let request_id = handler.request_id;
        self.fetch_handlers.push(handler);
        match end {
            End::FetchCancelled => {
                subscriber.fetch_cancel(&fetch).await.unwrap();
            }
            End::FetchHeaderNotSent | End::FetchNotClosed | End::FetchNotReset => {
                self.fetch_over_a_failing_stream(request_id, end).await;
            }
            _ => {
                let sender = self
                    .server
                    .publisher()
                    .create_fetch_stream(request_id)
                    .await
                    .unwrap();
                match end {
                    End::FetchClosed => sender.close().await.unwrap(),
                    End::FetchReset => sender
                        .reset(DataStreamResetCode::InternalError)
                        .await
                        .unwrap(),
                    End::FetchDropped => return drop(sender),
                    End::FetchStopped => {
                        let mut receiver = subscriber.accept_fetch_receiver(&fetch).await.unwrap();
                        receiver.stop();
                        while sender.send_object(&object_with_extensions()).await.is_ok() {
                            tokio::task::yield_now().await;
                        }
                    }
                    _ => unreachable!("not a FETCH end"),
                }
                self.fetch_senders.push(sender);
            }
        }
    }

    async fn fetch_over_a_failing_stream(&mut self, request_id: u64, end: End) {
        let failure = || {
            Err(TransportSendError::ConnectionLost {
                reason: "gone".into(),
            })
        };
        let mut stream = MockTransportSendStream::new();
        stream.expect_send().returning(move |_| {
            if end == End::FetchHeaderNotSent {
                failure()
            } else {
                Ok(())
            }
        });
        stream.expect_close().returning(failure);
        stream.expect_reset().returning(move |_| failure());
        stream
            .expect_poll_stopped()
            .returning(|_| std::task::Poll::Pending);
        let session = self.server.publisher().session;
        let (connection, wire_request_id) = session
            .connection_of(LogicalRequestId::new(request_id))
            .unwrap();
        let sender =
            FetchDataSender::new(session, &connection, Box::new(stream), wire_request_id).await;
        match end {
            End::FetchNotClosed => {
                let sender = sender.unwrap();
                assert!(sender.close().await.is_err());
                self.fetch_senders.push(sender);
            }
            End::FetchNotReset => {
                let sender = sender.unwrap();
                assert!(
                    sender
                        .reset(DataStreamResetCode::InternalError)
                        .await
                        .is_err()
                );
                self.fetch_senders.push(sender);
            }
            _ => assert!(sender.is_err()),
        }
    }

    async fn publish_namespace(&mut self, round: u64, end: End) {
        let publisher = self.client.publisher();
        let request = publisher.publish_namespace(namespace(round));
        let answer = async {
            let handler =
                next_matching!(&self.server, SessionEvent::PublishNamespace(handler) => handler);
            match end {
                End::PublishNamespaceRefused => {
                    refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                }
                End::PublishNamespaceUnhandled => {}
                _ => handler.ok().await.unwrap(),
            }
        };
        let (published, ()) = tokio::join!(request, answer);
        match end {
            End::PublishNamespaceDone => publisher
                .publish_namespace_done(namespace(round))
                .await
                .unwrap(),
            End::PublishNamespaceCancel => self
                .server
                .publisher()
                .publish_namespace_cancel(
                    namespace(round),
                    RequestErrorCode::Uninterested,
                    String::new(),
                )
                .await
                .unwrap(),
            _ => assert!(published.is_err(), "{published:?}"),
        }
    }

    async fn subscribe_namespace(&mut self, round: u64, end: End) {
        let subscriber = self.client.subscriber();
        let request = subscriber
            .subscribe_namespace(namespace(round), NamespaceInterest::NamespacesAndTracks);
        let answer = async {
            let handler =
                next_matching!(&self.server, SessionEvent::SubscribeNameSpace(handler) => handler);
            match end {
                End::SubscribeNamespaceRefused => {
                    refuse(handler.error(RequestErrorCode::InternalError, "no".to_string())).await;
                }
                End::SubscribeNamespaceUnhandled => {}
                _ => handler.ok().await.unwrap(),
            }
        };
        let (subscribed, ()) = tokio::join!(request, answer);
        if end == End::SubscribeNamespaceUnsubscribed {
            subscribed.unwrap();
            subscriber
                .unsubscribe_namespace(namespace(round))
                .await
                .unwrap();
        } else {
            assert!(subscribed.is_err(), "{subscribed:?}");
        }
    }

    async fn run(&mut self, end: End, round: u64) {
        match end {
            End::SubscribeRefused | End::SubscribeUnhandled => {
                self.subscribe_answered_with_an_error(round, end).await;
            }
            End::SubscribeUnsubscribed => {
                let (subscription, _) = self.subscribed(round).await;
                self.client
                    .subscriber()
                    .unsubscribe(&subscription)
                    .await
                    .unwrap();
            }
            End::SubscribePublishDone => {
                let (_, served) = self.subscribed(round).await;
                self.server
                    .publisher()
                    .publish_done(&served, PublishDoneCode::TrackEnded, 0, String::new())
                    .await
                    .unwrap();
            }
            End::SubscribeDuplicate => {
                // The server's PUBLISH of the track refuses the SUBSCRIBE,
                // which the client would otherwise not send.
                with_channel(&self.client, ControlChannel::forget_track_subscriptions);
                let refused = self
                    .client
                    .subscriber()
                    .subscribe(namespace(0), track(0), SubscribeOption::default())
                    .await;
                assert!(refused.is_err(), "{refused:?}");
            }
            End::SubscribeUpdate => {
                let subscription = self.updated.as_ref().expect("subscribed in `new`");
                self.client
                    .subscriber()
                    .update_forward(subscription, round.is_multiple_of(2))
                    .await
                    .unwrap();
                next_matching!(&self.server, SessionEvent::SubscribeUpdate(_));
            }
            End::PublishRefused
            | End::PublishUnhandled
            | End::PublishDone
            | End::PublishUnsubscribed => self.publish(round, end).await,
            End::TrackStatusOk | End::TrackStatusRefused | End::TrackStatusUnhandled => {
                self.track_status(round, end).await;
            }
            End::FetchRefused
            | End::FetchUnhandled
            | End::FetchCancelled
            | End::FetchClosed
            | End::FetchReset
            | End::FetchDropped
            | End::FetchStopped
            | End::FetchHeaderNotSent
            | End::FetchNotClosed
            | End::FetchNotReset => self.fetch(round, end).await,
            End::PublishNamespaceRefused
            | End::PublishNamespaceUnhandled
            | End::PublishNamespaceDone
            | End::PublishNamespaceCancel => self.publish_namespace(round, end).await,
            End::SubscribeNamespaceRefused
            | End::SubscribeNamespaceUnhandled
            | End::SubscribeNamespaceUnsubscribed => self.subscribe_namespace(round, end).await,
        }
    }
}

/// Three times as many requests in a row as may be open: one that is not
/// counted as ended leaves the client without a Request ID.
async fn assert_never_runs_out(end: End) {
    // Arrange
    let mut rounds = Rounds::new(end).await;

    // Act / Assert
    for round in 1..=3 * ALLOWED {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, rounds.run(end, round))
            .await
            .unwrap_or_else(|_| {
                let open = with_channel(&rounds.server, |channel| {
                    format!("{:?}", channel.peer_requests().open())
                });
                panic!("{end:?} stalled in round {round}, open: {open}")
            });
    }
}

macro_rules! never_runs_out {
    ($($name:ident => $end:ident,)*) => {
        $(
            #[tokio::test]
            async fn $name() {
                assert_never_runs_out(End::$end).await;
            }
        )*
    };
}

never_runs_out! {
    refused_subscribes_free_their_request => SubscribeRefused,
    unhandled_subscribes_free_their_request => SubscribeUnhandled,
    unsubscribed_subscribes_free_their_request => SubscribeUnsubscribed,
    subscribes_ended_by_publish_done_free_their_request => SubscribePublishDone,
    duplicate_subscribes_free_their_request => SubscribeDuplicate,
    subscribe_updates_open_no_request => SubscribeUpdate,
    refused_publishes_free_their_request => PublishRefused,
    unhandled_publishes_free_their_request => PublishUnhandled,
    finished_publishes_free_their_request => PublishDone,
    unsubscribed_publishes_free_their_request => PublishUnsubscribed,
    answered_track_statuses_free_their_request => TrackStatusOk,
    refused_track_statuses_free_their_request => TrackStatusRefused,
    unhandled_track_statuses_free_their_request => TrackStatusUnhandled,
    refused_fetches_free_their_request => FetchRefused,
    unhandled_fetches_free_their_request => FetchUnhandled,
    cancelled_fetches_free_their_request => FetchCancelled,
    closed_fetch_responses_free_their_request => FetchClosed,
    reset_fetch_responses_free_their_request => FetchReset,
    dropped_fetch_responses_free_their_request => FetchDropped,
    stopped_fetch_responses_free_their_request => FetchStopped,
    fetch_headers_not_sent_free_their_request => FetchHeaderNotSent,
    fetch_responses_not_closed_free_their_request => FetchNotClosed,
    fetch_responses_not_reset_free_their_request => FetchNotReset,
    refused_publish_namespaces_free_their_request => PublishNamespaceRefused,
    unhandled_publish_namespaces_free_their_request => PublishNamespaceUnhandled,
    withdrawn_publish_namespaces_free_their_request => PublishNamespaceDone,
    cancelled_publish_namespaces_free_their_request => PublishNamespaceCancel,
    refused_subscribe_namespaces_free_their_request => SubscribeNamespaceRefused,
    unhandled_subscribe_namespaces_free_their_request => SubscribeNamespaceUnhandled,
    unsubscribed_namespaces_free_their_request => SubscribeNamespaceUnsubscribed,
}

mod properties {
    use std::collections::HashMap;

    use crate::modules::moqt::domains::connection::WireRequestId;

    use proptest::{collection::vec, prelude::*, sample::Index};

    use super::super::{PeerRequest, PeerRequests};
    use crate::TrackNamespace;

    #[derive(Debug, Clone)]
    enum Op {
        /// The peer's next request, if it has a Request ID left.
        Open(Option<PeerRequest>),
        /// A message naming the Request ID of an open request and its kind.
        End(Index),
        /// A message naming the Request ID of an open request and another kind.
        EndAnotherKind(Index),
        /// A message naming a namespace.
        EndNamed(PeerRequest),
    }

    fn named() -> impl Strategy<Value = PeerRequest> {
        (any::<bool>(), 0..2u8).prop_map(|(publish, namespace)| {
            let namespace = TrackNamespace::from([format!("ns{namespace}")]);
            if publish {
                PeerRequest::PublishNamespace(namespace)
            } else {
                PeerRequest::SubscribeNamespace(namespace)
            }
        })
    }

    fn op() -> impl Strategy<Value = Op> {
        let opens = prop_oneof![
            Just(None),
            Just(Some(PeerRequest::Subscribe)),
            Just(Some(PeerRequest::Publish)),
            Just(Some(PeerRequest::Fetch)),
            Just(Some(PeerRequest::TrackStatus)),
            named().prop_map(Some),
        ];
        prop_oneof![
            4 => opens.prop_map(Op::Open),
            2 => any::<Index>().prop_map(Op::End),
            1 => any::<Index>().prop_map(Op::EndAnotherKind),
            1 => named().prop_map(Op::EndNamed),
        ]
    }

    proptest! {
        #[test]
        fn the_open_requests_match_a_set_and_stay_within_the_bound(
            allowed in 1..6u64,
            ops in vec(op(), 0..64),
        ) {
            // Arrange
            let mut peer = PeerRequests::new(0, 2 * allowed, allowed);
            let mut model: HashMap<WireRequestId, PeerRequest> = HashMap::new();
            let pick = |model: &HashMap<WireRequestId, PeerRequest>, index: Index| {
                let mut open: Vec<WireRequestId> = model.keys().copied().collect();
                open.sort_unstable();
                (!open.is_empty()).then(|| *index.get(&open))
            };
            let mut limit = 2 * allowed;

            for op in ops {
                // Act
                match op {
                    Op::Open(opens) => {
                        let next = WireRequestId::new(peer.next);
                        let full = model.len() as u64 == allowed;
                        let refused = peer.accept(next, opens.clone()).ok();
                        prop_assert_eq!(
                            refused.map(|refused| refused.is_some()),
                            Some(full && opens.is_some())
                        );
                        if let Some(opens) = opens && !full {
                            model.insert(next, opens);
                        }
                    }
                    Op::End(index) => {
                        if let Some(id) = pick(&model, index) {
                            let kind = model.remove(&id).unwrap();
                            peer.end(id, |request| *request == kind);
                        }
                    }
                    Op::EndAnotherKind(index) => {
                        if let Some(id) = pick(&model, index) {
                            let kind = model[&id].clone();
                            peer.end(id, |request| *request != kind);
                        }
                    }
                    Op::EndNamed(ended) => {
                        model.retain(|_, request| *request != ended);
                        peer.end_matching(&ended);
                    }
                }

                // Assert: the peer can open `allowed` requests and no more, and
                // always has a Request ID
                prop_assert_eq!(peer.open(), &model);
                let next = peer.next;
                let raised = peer.limit();
                prop_assert!(raised >= limit);
                limit = raised;
                let open = model.len() as u64;
                prop_assert!(open <= allowed);
                prop_assert!((limit - next) / 2 <= (allowed - open).max(1));
                prop_assert!(next < limit, "no Request ID left");
            }
        }
    }
}
