use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use moqt::{
    RequestErrorCode, TerminationErrorCode, TrackProperties,
    fetch::{FetchParams, JoinedSubscription, JoiningFetchRefusal},
    namespace::{NamespaceInterest, PublishNamespaceDoneHandler, UnsubscribeNamespaceHandler},
    object::{ContentExists, GroupOrder},
    publish::PublishDoneCode,
    subscribe::FilterType,
};
use tokio::sync::{mpsc, oneshot};

use crate::modules::{
    auth::verified_token::VerifiedToken,
    domain::{
        publish_done_reason::PublishDoneReason,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackKey, TrackName, TrackNamespace},
    },
    session::{
        Session,
        data_receiver::{
            fetch_receiver::UpstreamFetchReceiver,
            receiver::{DataReceiver, UpstreamData},
        },
        data_sender::{
            datagram_sender::DatagramSender, fetch_sender::FetchSender,
            stream_sender_factory::StreamSenderFactory,
        },
        handler::{
            fetch::FetchHandler, publish::PublishHandler,
            publish_namespace::PublishNamespaceHandler, subscribe::SubscribeHandler,
            subscribe_namespace::SubscribeNamespaceHandler,
        },
        moqt_session_event::MoqtSessionEvent,
        publisher::{PublishNamespaceResponse, Publisher},
        session_repository::NewSession,
        subscriber::{Subscriber, UpdateAnswered},
        subscription::{DownstreamSubscription, UpstreamSubscription},
    },
    test_support::{
        mock_session::{MockSubscribeUpdateHandler, UpdateDraft},
        ns, ns_path,
        relay_harness::{
            UpstreamTrack,
            mocks::downstream_client::{self as data, MockPublisher, SentPublishDone},
        },
    },
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Sent {
    PublishNamespaceOk {
        request_id: u64,
        track_namespace: String,
    },
    PublishNamespaceError(String),
    SubscribeNamespaceOk {
        prefix: String,
        interest: NamespaceInterest,
    },
    SubscribeNamespaceError {
        prefix: String,
        interest: NamespaceInterest,
    },
    PublishOk {
        request_id: u64,
    },
    PublishError {
        request_id: u64,
    },
    SubscribeOk {
        request_id: u64,
    },
    SubscribeError {
        request_id: u64,
        code: RequestErrorCode,
    },
    FetchOk {
        request_id: u64,
    },
    FetchError {
        request_id: u64,
        code: RequestErrorCode,
    },
    Subscribe {
        request_id: u64,
        track_key: TrackKey,
    },
    Unsubscribe {
        request_id: u64,
    },
    Publish {
        request_id: u64,
        track_key: TrackKey,
    },
    PublishDone {
        request_id: u64,
    },
    PublishNamespace(String),
    PublishNamespaceDone(String),
    Close(TerminationErrorCode),
    TrackStatusOk {
        request_id: u64,
    },
    TrackStatusError {
        request_id: u64,
        code: RequestErrorCode,
    },
    SubscribeNamespaceUpdateOk {
        prefix: String,
        new_prefix: String,
        interest: NamespaceInterest,
    },
    SubscribeNamespaceUpdateError {
        prefix: String,
        new_prefix: String,
        interest: NamespaceInterest,
        code: RequestErrorCode,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SubscribeAnswer {
    Accept,
    Refuse,
    /// The peer's PUBLISH of the track crossed the SUBSCRIBE, so moqt
    /// withdrew the SUBSCRIBE; the PUBLISH reaches the relay next
    /// (draft-18 §5.1).
    Withdrawn,
    /// The peer's PUBLISH of the track holds it on the connection, so moqt
    /// refused the SUBSCRIBE unsent (draft-18 §5.1).
    Duplicate,
    /// The peer refused the SUBSCRIBE with DUPLICATE_SUBSCRIPTION, as it does
    /// while its PUBLISH of the track is Pending (draft-18 §5.1); that
    /// PUBLISH travels on another stream and may reach the relay later.
    RefusedAsDuplicate,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PublishAnswer {
    Accept,
    AcceptWithForward(bool),
    Refuse,
    /// The peer has no stream left for the PUBLISH (draft-18 §6.1).
    Blocked,
}

struct PeerState {
    told: Mutex<Vec<Option<moqt::object::Location>>>,
    sent: Mutex<Vec<Sent>>,
    publish_done_statuses: Mutex<Vec<(PublishDoneCode, u64)>>,
    pending_subscribes: Mutex<BTreeMap<u64, oneshot::Sender<SubscribeAnswer>>>,
    pending_publishes: Mutex<BTreeMap<u64, oneshot::Sender<PublishAnswer>>>,
    forward_updates: Mutex<Vec<(u64, bool)>>,
    holds_update_answers: AtomicBool,
    stalls_update_writes: AtomicBool,
    fails_update_writes: AtomicBool,
    held_update_answers: Mutex<Vec<oneshot::Sender<Option<moqt::object::Location>>>>,
    /// The relay's requests take the odd Request IDs and the peer's the even
    /// ones, as a server's and a client's do.
    next_relay_request_id: AtomicU64,
    namespace_subscriptions: Mutex<Vec<(TrackNamespace, NamespaceInterest, u64)>>,
    takes_subscriptions: AtomicBool,
    receiver_of_objects: OnceLock<(
        MockPublisher,
        mpsc::UnboundedReceiver<moqt::object::StreamPriority>,
        mpsc::UnboundedReceiver<SentPublishDone>,
    )>,
    data_receiver: Mutex<Option<Box<dyn DataReceiver>>>,
}

impl PeerState {
    fn log(&self, sent: Sent) {
        self.sent.lock().unwrap().push(sent);
    }

    fn relay_request_id(&self) -> u64 {
        self.next_relay_request_id.fetch_add(2, Ordering::Relaxed)
    }

    fn forget_namespace_subscription(
        &self,
        prefix: &TrackNamespace,
        interest: NamespaceInterest,
        request_id: u64,
    ) {
        let mut subscriptions = self.namespace_subscriptions.lock().unwrap();
        if let Some(index) = subscriptions
            .iter()
            .position(|(held, held_interest, held_id)| {
                held == prefix && *held_interest == interest && *held_id == request_id
            })
        {
            subscriptions.remove(index);
        }
    }

    fn namespace_subscription_id(
        &self,
        prefix: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> Option<u64> {
        self.namespace_subscriptions
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(held, held_interest, _)| held == prefix && *held_interest == interest)
            .map(|&(_, _, request_id)| request_id)
    }
}

#[derive(Clone)]
pub(crate) struct ScriptedPeer {
    state: Arc<PeerState>,
    event_sender: mpsc::UnboundedSender<MoqtSessionEvent>,
    next_request_id: Arc<AtomicU64>,
}

impl ScriptedPeer {
    pub(crate) fn new_session(session_id: SessionId) -> (NewSession, Self) {
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        let state = Arc::new(PeerState {
            told: Mutex::default(),
            sent: Mutex::default(),
            publish_done_statuses: Mutex::default(),
            pending_subscribes: Mutex::default(),
            pending_publishes: Mutex::default(),
            forward_updates: Mutex::default(),
            holds_update_answers: AtomicBool::new(false),
            stalls_update_writes: AtomicBool::new(false),
            fails_update_writes: AtomicBool::new(false),
            held_update_answers: Mutex::default(),
            next_relay_request_id: AtomicU64::new(1),
            namespace_subscriptions: Mutex::default(),
            takes_subscriptions: AtomicBool::new(true),
            receiver_of_objects: OnceLock::new(),
            data_receiver: Mutex::default(),
        });
        let new_session = NewSession {
            session_id,
            session: Box::new(ScriptedSession {
                state: state.clone(),
                event_receiver: tokio::sync::Mutex::new(event_receiver),
            }),
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: VerifiedToken::full_access(),
        };
        let peer = Self {
            state,
            event_sender,
            next_request_id: Arc::default(),
        };
        (new_session, peer)
    }

    /// Makes the peer take the objects the relay sends it on a subscription.
    /// Without it an object sent to the peer panics.
    pub(crate) fn receive_objects(&self) -> mpsc::UnboundedReceiver<data::Sent> {
        let (publisher, observers) = MockPublisher::channel();
        assert!(
            self.state
                .receiver_of_objects
                .set((publisher, observers.priorities, observers.publish_done))
                .is_ok(),
            "receive_objects is called once"
        );
        observers.sent
    }

    /// The data the peer sends on the next subscription the relay ingests from
    /// it. Without it the peer sends none.
    pub(crate) fn feed_next_subscription(&self) -> UpstreamTrack {
        let (track, receiver) = UpstreamTrack::channel();
        *self.state.data_receiver.lock().unwrap() = Some(receiver);
        track
    }

    pub(crate) fn sent(&self) -> Vec<Sent> {
        self.state.sent.lock().unwrap().clone()
    }

    pub(crate) fn forward_updates(&self) -> Vec<(u64, bool)> {
        self.state.forward_updates.lock().unwrap().clone()
    }

    pub(crate) fn pending_subscribes(&self) -> Vec<u64> {
        let pending = self.state.pending_subscribes.lock().unwrap();
        pending.keys().copied().collect()
    }

    pub(crate) fn pending_publishes(&self) -> Vec<u64> {
        let pending = self.state.pending_publishes.lock().unwrap();
        pending.keys().copied().collect()
    }

    pub(crate) fn answer_subscribe(&self, request_id: u64, answer: SubscribeAnswer) {
        let mut pending = self.state.pending_subscribes.lock().unwrap();
        if let Some(answer_sender) = pending.remove(&request_id) {
            let _ = answer_sender.send(answer);
        }
    }

    pub(crate) fn answer_publish(&self, request_id: u64, answer: PublishAnswer) {
        let mut pending = self.state.pending_publishes.lock().unwrap();
        if let Some(answer_sender) = pending.remove(&request_id) {
            let _ = answer_sender.send(answer);
        }
    }

    /// Leaves every later Forward State update unanswered until
    /// `answer_updates`.
    pub(crate) fn hold_update_answers(&self) {
        self.state
            .holds_update_answers
            .store(true, Ordering::Relaxed);
    }

    pub(crate) fn stall_update_writes(&self) {
        self.state
            .stalls_update_writes
            .store(true, Ordering::Relaxed);
    }

    /// Fails every later write of a Forward State update.
    pub(crate) fn fail_update_writes(&self) {
        self.state
            .fails_update_writes
            .store(true, Ordering::Relaxed);
    }

    /// Answers the held updates with an error.
    pub(crate) fn refuse_updates(&self) {
        self.state.held_update_answers.lock().unwrap().clear();
    }

    /// Answers the held updates with `largest` as LARGEST_OBJECT.
    pub(crate) fn answer_updates(&self, largest: moqt::object::Location) {
        self.answer_updates_with(Some(largest));
    }

    /// Answers the held updates, with LARGEST_OBJECT when `largest` is set.
    pub(crate) fn answer_updates_with(&self, largest: Option<moqt::object::Location>) {
        for answer_sender in self.state.held_update_answers.lock().unwrap().drain(..) {
            let _ = answer_sender.send(largest);
        }
    }

    /// Answers only the oldest held update.
    pub(crate) fn answer_first_update(&self, largest: Option<moqt::object::Location>) {
        let mut held = self.state.held_update_answers.lock().unwrap();
        if !held.is_empty() {
            let _ = held.remove(0).send(largest);
        }
    }

    /// The Largest Object of each SUBSCRIBE_OK the peer got.
    pub(crate) fn told(&self) -> Vec<Option<moqt::object::Location>> {
        self.state.told.lock().unwrap().clone()
    }

    /// With `false`, the peer understands no track's properties and a
    /// SUBSCRIBE_OK to it cannot be sent.
    pub(crate) fn take_subscriptions(&self, takes: bool) {
        self.state
            .takes_subscriptions
            .store(takes, Ordering::Relaxed);
    }

    fn send(&self, event: MoqtSessionEvent) {
        self.event_sender
            .send(event)
            .expect("the repository holds the session until its worker handled Disconnected");
    }

    fn request_id(&self) -> u64 {
        self.next_request_id.fetch_add(2, Ordering::Relaxed)
    }

    pub(crate) fn publish_namespace(&self, track_namespace: &str) {
        self.send(MoqtSessionEvent::PublishNamespace(Box::new(
            ScriptedPublishNamespace {
                state: self.state.clone(),
                request_id: self.request_id(),
                track_namespace: ns(track_namespace),
            },
        )));
    }

    /// Withdraws the PUBLISH_NAMESPACE `request_id`, as a draft-18 peer does.
    /// `None` withdraws the namespace, as a draft-14 peer does: its
    /// PUBLISH_NAMESPACE_DONE names no request.
    pub(crate) fn publish_namespace_done(&self, track_namespace: &str, request_id: Option<u64>) {
        self.send(MoqtSessionEvent::PublishNamespaceDone(
            PublishNamespaceDoneHandler {
                track_namespace: ns(track_namespace),
                request_id,
            },
        ));
    }

    pub(crate) fn subscribe_namespace(&self, prefix: &str, interest: NamespaceInterest) {
        let request_id = self.request_id();
        self.state
            .namespace_subscriptions
            .lock()
            .unwrap()
            .push((ns(prefix), interest, request_id));
        self.send(MoqtSessionEvent::SubscribeNamespace(Box::new(
            ScriptedSubscribeNamespace {
                state: self.state.clone(),
                prefix: ns(prefix),
                interest,
                request_id,
            },
        )));
    }

    pub(crate) fn unsubscribe_namespace(&self, prefix: &str, interest: NamespaceInterest) {
        let request_id = self.state.namespace_subscription_id(&ns(prefix), interest);
        if let Some(request_id) = request_id {
            self.state
                .forget_namespace_subscription(&ns(prefix), interest, request_id);
        }
        self.send(MoqtSessionEvent::UnsubscribeNamespace(
            UnsubscribeNamespaceHandler {
                track_namespace_prefix: ns(prefix),
                interest,
                request_id,
            },
        ));
    }

    /// A draft-18 REQUEST_UPDATE moving a namespace subscription's prefix
    /// (draft-18 §10.9.2).
    pub(crate) fn update_namespace_prefix(
        &self,
        prefix: &str,
        new_prefix: &str,
        interest: NamespaceInterest,
    ) {
        let request_id = self
            .state
            .namespace_subscription_id(&ns(prefix), interest)
            .expect("the peer updates a namespace subscription it sent");
        self.send(MoqtSessionEvent::SubscribeNamespaceUpdate(Box::new(
            ScriptedSubscribeNamespaceUpdate {
                request_id,
                state: self.state.clone(),
                prefix: ns(prefix),
                new_prefix: ns(new_prefix),
                interest,
            },
        )));
    }

    pub(crate) fn track_status(&self, track_key: &TrackKey) -> u64 {
        let request_id = self.request_id();
        self.send(MoqtSessionEvent::TrackStatus(Box::new(
            ScriptedTrackStatus {
                state: self.state.clone(),
                request_id,
                track_key: track_key.clone(),
            },
        )));
        request_id
    }

    pub(crate) fn publish(&self, track_key: &TrackKey) -> u64 {
        self.publish_with_forward(track_key, true, ContentExists::False)
    }

    pub(crate) fn publish_on_demand(&self, track_key: &TrackKey) -> u64 {
        self.publish_with_forward(track_key, false, ContentExists::False)
    }

    /// An on-demand PUBLISH naming `largest` as LARGEST_OBJECT.
    pub(crate) fn publish_on_demand_holding(
        &self,
        track_key: &TrackKey,
        largest: moqt::object::Location,
    ) -> u64 {
        let content_exists = ContentExists::True { location: largest };
        self.publish_with_forward(track_key, false, content_exists)
    }

    fn publish_with_forward(
        &self,
        track_key: &TrackKey,
        forward: bool,
        content_exists: ContentExists,
    ) -> u64 {
        let request_id = self.request_id();
        self.send(MoqtSessionEvent::Publish(Box::new(ScriptedPublish {
            state: self.state.clone(),
            request_id,
            track_key: track_key.clone(),
            forward,
            content_exists,
        })));
        request_id
    }

    pub(crate) fn publish_done(&self, request_id: u64) {
        self.publish_done_counting(request_id, 0);
    }

    pub(crate) fn publish_done_counting(&self, request_id: u64, stream_count: u64) {
        self.send(MoqtSessionEvent::PublishDone {
            request_id,
            reason: PublishDoneReason {
                status_code: PublishDoneCode::TrackEnded,
                error_reason: "track ended".to_string(),
            },
            stream_count,
        });
    }

    pub(crate) fn subscribe(&self, track_key: &TrackKey) -> u64 {
        self.send_subscribe(track_key, true, None)
    }

    pub(crate) fn subscribe_awaiting(
        &self,
        track_key: &TrackKey,
        rendezvous_timeout: std::time::Duration,
    ) -> u64 {
        self.send_subscribe(track_key, true, Some(rendezvous_timeout))
    }

    /// A SUBSCRIBE in Forward State 0.
    pub(crate) fn subscribe_paused_awaiting(
        &self,
        track_key: &TrackKey,
        rendezvous_timeout: std::time::Duration,
    ) -> u64 {
        self.send_subscribe(track_key, false, Some(rendezvous_timeout))
    }

    fn send_subscribe(
        &self,
        track_key: &TrackKey,
        forward: bool,
        rendezvous_timeout: Option<std::time::Duration>,
    ) -> u64 {
        let request_id = self.request_id();
        self.send(MoqtSessionEvent::Subscribe(Box::new(ScriptedSubscribe {
            state: self.state.clone(),
            request_id,
            track_key: track_key.clone(),
            forward,
            rendezvous_timeout,
        })));
        request_id
    }

    pub(crate) fn fetch_cancel(&self, request_id: u64) {
        self.send(MoqtSessionEvent::FetchCancel { request_id });
    }

    pub(crate) fn joining_fetch(&self, joining_request_id: u64) -> u64 {
        let request_id = self.request_id();
        self.send(MoqtSessionEvent::Fetch(Box::new(ScriptedFetch {
            state: self.state.clone(),
            request_id,
            joining_request_id,
        })));
        request_id
    }

    pub(crate) fn unsubscribe(&self, request_id: u64) {
        self.send(MoqtSessionEvent::Unsubscribe { request_id });
    }

    /// The status code and Stream Count of each PUBLISH_DONE the peer got.
    pub(crate) fn publish_done_statuses(&self) -> Vec<(PublishDoneCode, u64)> {
        self.state.publish_done_statuses.lock().unwrap().clone()
    }

    /// Returns the Largest Objects the update is answered with.
    pub(crate) fn update_forward(
        &self,
        subscription_request_id: u64,
        forward: bool,
    ) -> Arc<Mutex<Vec<Option<moqt::object::Location>>>> {
        self.update(MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft18,
            subscription_request_id,
            forward,
            None,
        ))
    }

    pub(crate) fn update(
        &self,
        handler: MockSubscribeUpdateHandler,
    ) -> Arc<Mutex<Vec<Option<moqt::object::Location>>>> {
        let answers = handler.answers.clone();
        self.send(MoqtSessionEvent::SubscribeUpdate(Box::new(handler)));
        answers
    }

    pub(crate) fn disconnect(&self) {
        self.state.pending_subscribes.lock().unwrap().clear();
        self.state.pending_publishes.lock().unwrap().clear();
        self.send(MoqtSessionEvent::Disconnected());
    }
}

struct ScriptedSession {
    state: Arc<PeerState>,
    event_receiver: tokio::sync::Mutex<mpsc::UnboundedReceiver<MoqtSessionEvent>>,
}

impl Session for ScriptedSession {
    fn as_publisher(&self) -> Box<dyn Publisher> {
        Box::new(self.state.clone())
    }

    fn as_subscriber(&self) -> Box<dyn Subscriber> {
        Box::new(self.state.clone())
    }

    fn receive_moqt_session_event(&self) -> BoxFuture<'_, anyhow::Result<MoqtSessionEvent>> {
        Box::pin(async move {
            self.event_receiver
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| anyhow::anyhow!("the test dropped the peer"))
        })
    }

    fn close(&self, code: TerminationErrorCode, _reason: &str) {
        self.state.log(Sent::Close(code));
    }

    fn go_away(&self, _new_session_uri: String) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn transport_stats(&self) -> moqt::TransportStats {
        moqt::TransportStats::default()
    }

    fn transport_addresses(&self) -> moqt::server::TransportAddresses {
        moqt::server::TransportAddresses::default()
    }

    fn version(&self) -> moqt::Version {
        moqt::Version::Draft18
    }

    fn cleaned_peer_implementation(&self) -> Option<String> {
        None
    }

    fn url_scheme(&self) -> &'static str {
        "moqt"
    }
}

impl Publisher for Arc<PeerState> {
    fn send_publish_namespace(
        &self,
        namespaces: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<PublishNamespaceResponse>> {
        Box::pin(async move {
            self.log(Sent::PublishNamespace(ns_path(&namespaces)));
            Ok(Box::pin(std::future::pending()) as PublishNamespaceResponse)
        })
    }

    fn send_subscribed_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Option<PublishNamespaceResponse>>> {
        Box::pin(async move {
            let covered =
                self.namespace_subscriptions
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(prefix, interest, _)| {
                        interest.includes_namespaces() && namespace.starts_with(prefix)
                    });
            if !covered {
                return Ok(None);
            }
            self.send_publish_namespace(namespace).await.map(Some)
        })
    }

    fn send_publish_namespace_done(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.log(Sent::PublishNamespaceDone(ns_path(&namespace)));
            Ok(())
        })
    }

    fn send_publish(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        content_exists: ContentExists,
        _track_properties: TrackProperties,
        forward: bool,
    ) -> BoxFuture<'_, Result<DownstreamSubscription, moqt::RequestFailure>> {
        Box::pin(async move {
            let request_id = self.relay_request_id();
            let (answer_sender, answer_receiver) = oneshot::channel();
            self.log(Sent::Publish {
                request_id,
                track_key: TrackKey::new(track_namespace.clone(), track_name.clone()),
            });
            self.pending_publishes
                .lock()
                .unwrap()
                .insert(request_id, answer_sender);
            let forward = match answer_receiver.await {
                Ok(PublishAnswer::Accept) => forward,
                Ok(PublishAnswer::AcceptWithForward(forward)) => forward,
                Ok(PublishAnswer::Refuse) => {
                    return Err(moqt::RequestFailure::Rejected {
                        request_id,
                        code: RequestErrorCode::InternalError,
                        reason: "refused".to_string(),
                    });
                }
                Ok(PublishAnswer::Blocked) => return Err(moqt::RequestFailure::PublishBlocked),
                Err(_) => return Err(moqt::RequestFailure::SessionClosed(None)),
            };
            Ok(DownstreamSubscription::from(
                moqt::Subscription::PublisherInitiated(moqt::PublisherInitiatedSubscription {
                    request_id,
                    track_namespace,
                    track_name,
                    track_alias: request_id,
                    group_order: GroupOrder::Ascending,
                    content_exists,
                    subscriber_priority: 128,
                    forward,
                    filter_type: FilterType::LargestObject,
                    delivery_timeout: None,
                    new_group_request: None,
                    track_properties: TrackProperties::default(),
                    last_update: moqt::LastSubscribeUpdate::default(),
                    end: moqt::SubscriptionEnd::default(),
                }),
            ))
        })
    }

    fn send_publish_done<'a>(
        &'a self,
        subscription: &'a DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        _error_reason: String,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.publish_done_statuses
                .lock()
                .unwrap()
                .push((status_code, stream_count));
            self.log(Sent::PublishDone {
                request_id: subscription.request_id(),
            });
            Ok(())
        })
    }

    fn mixes_forwarding_preferences(&self) -> bool {
        true
    }

    fn new_stream_factory(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory> {
        let (publisher, ..) = self.receiver_of_objects.get().expect("receive_objects");
        publisher.new_stream_factory(downstream_subscription)
    }

    fn new_datagram(
        &self,
        downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender> {
        let (publisher, ..) = self.receiver_of_objects.get().expect("receive_objects");
        publisher.new_datagram(downstream_subscription)
    }

    fn new_fetch_sender(
        &self,
        _request_id: u64,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn FetchSender>>> {
        Box::pin(async move { unimplemented!("a scripted peer sends no FETCH") })
    }
}

impl Subscriber for Arc<PeerState> {
    fn send_subscribe(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        _option: moqt::subscribe::SubscribeOption,
    ) -> BoxFuture<'_, Result<UpstreamSubscription, moqt::RequestFailure>> {
        Box::pin(async move {
            let request_id = self.relay_request_id();
            let (answer_sender, answer_receiver) = oneshot::channel();
            self.log(Sent::Subscribe {
                request_id,
                track_key: TrackKey::new(track_namespace.clone(), track_name.clone()),
            });
            self.pending_subscribes
                .lock()
                .unwrap()
                .insert(request_id, answer_sender);
            match answer_receiver.await {
                Ok(SubscribeAnswer::Accept) => Ok(UpstreamSubscription::from(
                    moqt::Subscription::SubscriberInitiated(
                        moqt::SubscriberInitiatedSubscription {
                            request_id,
                            track_namespace,
                            track_name,
                            track_alias: request_id,
                            expires: Duration::ZERO,
                            group_order: GroupOrder::Ascending,
                            subscriber_priority: 128,
                            forward: true,
                            content_exists: ContentExists::False,
                            filter_type: FilterType::LargestObject,
                            track_properties: TrackProperties::default(),
                            last_update: moqt::LastSubscribeUpdate::default(),
                            end: moqt::SubscriptionEnd::default(),
                        },
                    ),
                )),
                Ok(SubscribeAnswer::Refuse) => Err(moqt::RequestFailure::Rejected {
                    request_id,
                    code: RequestErrorCode::TrackDoesNotExist,
                    reason: "refused".to_string(),
                }),
                Ok(SubscribeAnswer::Withdrawn) => Err(moqt::RequestFailure::Withdrawn),
                Ok(SubscribeAnswer::Duplicate) => Err(moqt::RequestFailure::DuplicateSubscription),
                Ok(SubscribeAnswer::RefusedAsDuplicate) => Err(moqt::RequestFailure::Rejected {
                    request_id,
                    code: RequestErrorCode::DuplicateSubscription,
                    reason: "duplicate subscription".to_string(),
                }),
                Err(_) => Err(moqt::RequestFailure::SessionClosed(None)),
            }
        })
    }

    fn send_unsubscribe<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.log(Sent::Unsubscribe {
                request_id: subscription.request_id(),
            });
            Ok(())
        })
    }

    fn send_new_group_request<'a>(
        &'a self,
        _subscription: &'a UpstreamSubscription,
        _new_group_request: u64,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move { Ok(true) })
    }

    fn send_forward_update<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
        forward: bool,
    ) -> BoxFuture<'a, anyhow::Result<UpdateAnswered>> {
        Box::pin(async move {
            self.forward_updates
                .lock()
                .unwrap()
                .push((subscription.request_id(), forward));
            if self.fails_update_writes.load(Ordering::Relaxed) {
                anyhow::bail!("the update cannot be written");
            }
            if self.stalls_update_writes.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            if !self.holds_update_answers.load(Ordering::Relaxed) {
                return Ok(Box::pin(std::future::ready(Ok(None))) as UpdateAnswered);
            }
            let (answer_sender, answer) = oneshot::channel();
            self.held_update_answers.lock().unwrap().push(answer_sender);
            Ok(Box::pin(async { Ok(answer.await?) }) as UpdateAnswered)
        })
    }

    fn send_subscribe_namespace(
        &self,
        _namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            unimplemented!("a scripted peer is a client; the relay subscribes namespaces at relays")
        })
    }

    fn send_unsubscribe_namespace(
        &self,
        _namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Vec<u64>>> {
        Box::pin(async move {
            unimplemented!("a scripted peer is a client; the relay subscribes namespaces at relays")
        })
    }

    fn create_data_receiver<'a>(
        &'a mut self,
        _subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn DataReceiver>>> {
        Box::pin(async move {
            let fed = self.data_receiver.lock().unwrap().take();
            Ok(fed.unwrap_or_else(|| Box::new(NoData)))
        })
    }

    fn send_fetch(
        &mut self,
        _track_namespace: TrackNamespace,
        _track_name: TrackName,
        _start_location: moqt::object::Location,
        _end_location: moqt::object::Location,
        _option: moqt::fetch::FetchOption,
    ) -> BoxFuture<'_, Result<moqt::fetch::FetchHandle, moqt::RequestFailure>> {
        Box::pin(async move { unimplemented!("a scripted peer sends no FETCH") })
    }

    fn create_fetch_receiver<'a>(
        &'a mut self,
        _handle: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn UpstreamFetchReceiver>>> {
        Box::pin(async move { unimplemented!("a scripted peer sends no FETCH") })
    }

    fn send_fetch_cancel<'a>(
        &'a self,
        _fetch: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { unimplemented!("a scripted peer sends no FETCH") })
    }
}

struct NoData;

impl DataReceiver for NoData {
    fn next(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<UpstreamData>, moqt::object::MalformedTrackError>> {
        Box::pin(async move { std::future::pending().await })
    }

    fn compares_duplicate_status(&self) -> bool {
        true
    }
}

struct ScriptedPublishNamespace {
    state: Arc<PeerState>,
    request_id: u64,
    track_namespace: TrackNamespace,
}

impl PublishNamespaceHandler for ScriptedPublishNamespace {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_namespace
    }

    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::PublishNamespaceOk {
                request_id: self.request_id,
                track_namespace: ns_path(&self.track_namespace),
            });
            Ok(())
        })
    }

    fn error(
        &self,
        _code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state
                .log(Sent::PublishNamespaceError(ns_path(&self.track_namespace)));
            Ok(())
        })
    }
}

struct ScriptedSubscribeNamespace {
    state: Arc<PeerState>,
    prefix: TrackNamespace,
    interest: NamespaceInterest,
    request_id: u64,
}

impl SubscribeNamespaceHandler for ScriptedSubscribeNamespace {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest
    }

    fn forward(&self) -> bool {
        true
    }

    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::SubscribeNamespaceOk {
                prefix: ns_path(&self.prefix),
                interest: self.interest,
            });
            Ok(())
        })
    }

    fn error(
        &self,
        _code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state
                .forget_namespace_subscription(&self.prefix, self.interest, self.request_id);
            self.state.log(Sent::SubscribeNamespaceError {
                prefix: ns_path(&self.prefix),
                interest: self.interest,
            });
            Ok(())
        })
    }
}

struct ScriptedPublish {
    state: Arc<PeerState>,
    request_id: u64,
    track_key: TrackKey,
    forward: bool,
    content_exists: ContentExists,
}

impl PublishHandler for ScriptedPublish {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_key.track_namespace
    }

    fn track_name(&self) -> &TrackName {
        &self.track_key.track_name
    }

    fn track_alias(&self) -> u64 {
        self.request_id
    }

    fn _group_order(&self) -> GroupOrder {
        GroupOrder::Ascending
    }

    fn _content_exists(&self) -> ContentExists {
        self.content_exists
    }

    fn _forward(&self) -> bool {
        self.forward
    }

    fn subscription(&self) -> UpstreamSubscription {
        UpstreamSubscription::from(moqt::PublisherInitiatedSubscription {
            request_id: self.request_id,
            track_namespace: self.track_key.track_namespace.clone(),
            track_name: self.track_key.track_name.clone(),
            track_alias: self.request_id,
            group_order: GroupOrder::Ascending,
            content_exists: self.content_exists,
            subscriber_priority: 0,
            forward: true,
            filter_type: FilterType::LargestObject,
            delivery_timeout: None,
            new_group_request: None,
            track_properties: TrackProperties::default(),
            last_update: moqt::LastSubscribeUpdate::default(),
            end: moqt::SubscriptionEnd::default(),
        })
    }

    fn accept_data_receiver(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {})
    }

    fn ok(&self, _forward: bool) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::PublishOk {
                request_id: self.request_id,
            });
            Ok(())
        })
    }

    fn error(
        &self,
        _code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::PublishError {
                request_id: self.request_id,
            });
            Ok(())
        })
    }
}

struct ScriptedSubscribe {
    state: Arc<PeerState>,
    request_id: u64,
    track_key: TrackKey,
    forward: bool,
    rendezvous_timeout: Option<std::time::Duration>,
}

impl SubscribeHandler for ScriptedSubscribe {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn subscribe_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_key.track_namespace
    }

    fn track_name(&self) -> &TrackName {
        &self.track_key.track_name
    }

    fn _subscriber_priority(&self) -> u8 {
        128
    }

    fn _group_order(&self) -> GroupOrder {
        GroupOrder::Ascending
    }

    fn forward(&self) -> bool {
        self.forward
    }

    fn _filter_type(&self) -> FilterType {
        FilterType::LargestObject
    }

    fn new_group_request(&self) -> Option<u64> {
        None
    }

    fn delivery_timeout(&self) -> Option<Duration> {
        None
    }

    fn rendezvous_timeout(&self) -> Option<std::time::Duration> {
        self.rendezvous_timeout
    }

    fn cancelled(&self) {}

    fn allocate_track_alias(&self) -> u64 {
        self.request_id
    }

    fn understands(&self, _track_properties: &TrackProperties) -> bool {
        self.state.takes_subscriptions.load(Ordering::Relaxed)
    }

    fn ok_with_track_alias(
        &self,
        _track_alias: u64,
        _expires: Duration,
        content_exists: ContentExists,
        _track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.state
                .told
                .lock()
                .unwrap()
                .push(content_exists.largest());
            anyhow::ensure!(
                self.state.takes_subscriptions.load(Ordering::Relaxed),
                "the peer takes no subscription"
            );
            self.state.log(Sent::SubscribeOk {
                request_id: self.request_id,
            });
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::SubscribeError {
                request_id: self.request_id,
                code,
            });
            Ok(())
        })
    }

    fn to_downstream_subscription(&self, track_alias: u64) -> DownstreamSubscription {
        DownstreamSubscription::from(moqt::Subscription::SubscriberInitiated(
            moqt::SubscriberInitiatedSubscription {
                request_id: self.request_id,
                track_namespace: self.track_key.track_namespace.clone(),
                track_name: self.track_key.track_name.clone(),
                track_alias,
                expires: Duration::ZERO,
                group_order: GroupOrder::Ascending,
                subscriber_priority: 128,
                forward: true,
                content_exists: ContentExists::False,
                filter_type: FilterType::LargestObject,
                track_properties: TrackProperties::default(),
                last_update: moqt::LastSubscribeUpdate::default(),
                end: moqt::SubscriptionEnd::default(),
            },
        ))
    }
}

struct ScriptedFetch {
    state: Arc<PeerState>,
    request_id: u64,
    joining_request_id: u64,
}

impl FetchHandler for ScriptedFetch {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn group_order(&self) -> GroupOrder {
        GroupOrder::Ascending
    }

    fn fetch_params(&self) -> FetchParams {
        FetchParams::RelativeJoining {
            joining_request_id: self.joining_request_id,
            joining_start: 0,
        }
    }

    fn fill_timeout(&self) -> Option<std::time::Duration> {
        None
    }

    fn marks_unknown_ranges(&self) -> bool {
        true
    }

    fn understands(&self, _track_properties: &TrackProperties) -> bool {
        true
    }

    fn check_joining(&self, _subscription: JoinedSubscription) -> Result<(), JoiningFetchRefusal> {
        Ok(())
    }

    fn ok(
        &self,
        _end_of_track: bool,
        _end_location: moqt::object::Location,
        _track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.state.log(Sent::FetchOk {
                request_id: self.request_id,
            });
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::FetchError {
                request_id: self.request_id,
                code,
            });
            Ok(())
        })
    }
}

struct ScriptedTrackStatus {
    state: Arc<PeerState>,
    request_id: u64,
    track_key: TrackKey,
}

impl crate::modules::session::handler::track_status::TrackStatusHandler for ScriptedTrackStatus {
    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_key.track_namespace
    }

    fn track_name(&self) -> &TrackName {
        &self.track_key.track_name
    }

    fn authorization_tokens(&self) -> &[moqt::AuthorizationToken] {
        &[]
    }

    fn ok(
        &self,
        _expires: Duration,
        _content_exists: ContentExists,
        _track_properties: TrackProperties,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::TrackStatusOk {
                request_id: self.request_id,
            });
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.state.log(Sent::TrackStatusError {
                request_id: self.request_id,
                code,
            });
            Ok(())
        })
    }
}

struct ScriptedSubscribeNamespaceUpdate {
    request_id: u64,
    state: Arc<PeerState>,
    prefix: TrackNamespace,
    new_prefix: TrackNamespace,
    interest: NamespaceInterest,
}

impl crate::modules::session::handler::subscribe_namespace_update::SubscribeNamespaceUpdateHandler
    for ScriptedSubscribeNamespaceUpdate
{
    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.prefix
    }

    fn new_track_namespace_prefix(&self) -> &TrackNamespace {
        &self.new_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest
    }

    fn ok(&self) -> BoxFuture<'_, moqt::namespace::PrefixUpdateAnswer> {
        Box::pin(async move {
            self.state
                .forget_namespace_subscription(&self.prefix, self.interest, self.request_id);
            self.state.namespace_subscriptions.lock().unwrap().push((
                self.new_prefix.clone(),
                self.interest,
                self.request_id,
            ));
            self.state.log(Sent::SubscribeNamespaceUpdateOk {
                prefix: ns_path(&self.prefix),
                new_prefix: ns_path(&self.new_prefix),
                interest: self.interest,
            });
            moqt::namespace::PrefixUpdateAnswer::Accepted
        })
    }

    fn error(&self, code: RequestErrorCode, _reason_phrase: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.state.log(Sent::SubscribeNamespaceUpdateError {
                prefix: ns_path(&self.prefix),
                new_prefix: ns_path(&self.new_prefix),
                interest: self.interest,
                code,
            });
        })
    }
}
