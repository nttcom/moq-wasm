use futures::future::BoxFuture;
use moqt::publish::PublishDoneCode;
use moqt::{RequestErrorCode, TrackProperties};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use moqt::{
    TerminationErrorCode,
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
    object::{ContentExists, GroupOrder},
    subscribe::FilterType,
};
use tokio::sync::{mpsc, oneshot};

use crate::modules::{
    auth::verified_token::VerifiedToken,
    domain::{
        publish_done_reason::PublishDoneReason,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackName, TrackNamespace},
    },
    session::{
        Session,
        data_receiver::{
            fetch_receiver::UpstreamFetchReceiver,
            receiver::{DataReceiver, UpstreamData},
            stream_receiver::StreamReceiver,
        },
        data_sender::{
            datagram_sender::DatagramSender, fetch_sender::FetchSender,
            stream_sender_factory::StreamSenderFactory,
        },
        handler::{
            fetch::FetchHandler, publish::PublishHandler,
            publish_namespace::PublishNamespaceHandler, subscribe::SubscribeHandler,
            subscribe_namespace::SubscribeNamespaceHandler,
            subscribe_namespace_update::SubscribeNamespaceUpdateHandler,
            subscribe_update::SubscribeUpdateHandler,
        },
        moqt_session_event::MoqtSessionEvent,
        publisher::{PublishNamespaceResponse, Publisher},
        session_event::SessionEvent,
        session_repository::{NewSession, SessionAdded, SessionRepository},
        subscriber::{Subscriber, UpdateAnswered},
        subscription::{DownstreamSubscription, UpstreamSubscription},
    },
    test_support::{
        ns, ns_path,
        relay_harness::{
            FetchSent, MockFetchSender, UnknownRangeDraft,
            fixtures::subscription::make_subscription,
        },
    },
};

pub(crate) const PUBLISH_REQUEST_ID: u64 = 8;
pub(crate) const PUBLISH_TRACK_ALIAS: u64 = 3;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SentPublish {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) track_name: TrackName,
    pub(crate) content_exists: ContentExists,
    pub(crate) track_properties: TrackProperties,
    pub(crate) forward: bool,
}

type InjectedSessionEvent = anyhow::Result<MoqtSessionEvent>;

type StreamSource = mpsc::UnboundedReceiver<Box<dyn StreamReceiver>>;

/// What `create_data_receiver` returns, decided in the poll that returns it.
pub(crate) type ReceiverCreation =
    Box<dyn FnOnce() -> anyhow::Result<Box<dyn DataReceiver>> + Send>;

const UPSTREAM_FETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct RecordedControlMessages {
    event_sender: mpsc::UnboundedSender<InjectedSessionEvent>,
    event_receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<InjectedSessionEvent>>>,
    receiver_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    receiver_script: Arc<Mutex<Option<oneshot::Receiver<ReceiverCreation>>>>,
    stream_source: Arc<Mutex<Option<StreamSource>>>,
    data_receivers: Arc<Mutex<Vec<u64>>>,
    ingests_stopped: Arc<Mutex<Vec<u64>>>,
    unsubscribed_request_ids: Arc<Mutex<Vec<u64>>>,
    unsubscribe_gate: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    pub(crate) fetch_cancelled_request_ids: Arc<Mutex<Vec<u64>>>,
    fetch_fill_timeouts: Arc<Mutex<Vec<Option<std::time::Duration>>>>,
    fetch_senders_opened: Arc<Mutex<Vec<u64>>>,
    fetch_response: Arc<Mutex<Option<mpsc::UnboundedReceiver<FetchSent>>>>,
    new_group_requests: Arc<std::sync::Mutex<Vec<u64>>>,
    forward_updates: Arc<Mutex<Vec<bool>>>,
    forward_update_gate: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    subscribed_track_names: Arc<Mutex<Vec<String>>>,
    closes: Arc<Mutex<Vec<(TerminationErrorCode, String)>>>,
    go_aways: Arc<Mutex<Vec<String>>>,
    holds_go_away: Arc<std::sync::atomic::AtomicBool>,
    namespace_announcements: Arc<Mutex<Vec<String>>>,
    namespace_subscriptions: Arc<Mutex<Vec<String>>>,
    refuses_namespace_subscriptions: Arc<std::sync::atomic::AtomicBool>,
    namespace_subscription_gate: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    ended_by_namespace_unsubscribe: Arc<Mutex<Vec<u64>>>,
    publishes: Arc<Mutex<Vec<SentPublish>>>,
    publish_dones: Arc<Mutex<Vec<(u64, PublishDoneReason)>>>,
}

impl Default for RecordedControlMessages {
    fn default() -> Self {
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        Self {
            event_sender,
            event_receiver: Arc::new(tokio::sync::Mutex::new(event_receiver)),
            receiver_gate: Arc::default(),
            receiver_script: Arc::default(),
            stream_source: Arc::default(),
            data_receivers: Arc::default(),
            ingests_stopped: Arc::default(),
            unsubscribed_request_ids: Arc::default(),
            unsubscribe_gate: Arc::default(),
            fetch_cancelled_request_ids: Arc::default(),
            fetch_fill_timeouts: Arc::default(),
            fetch_senders_opened: Arc::default(),
            fetch_response: Arc::default(),
            subscribed_track_names: Arc::default(),
            closes: Arc::default(),
            go_aways: Arc::default(),
            holds_go_away: Arc::default(),
            namespace_announcements: Arc::default(),
            namespace_subscriptions: Arc::default(),
            refuses_namespace_subscriptions: Arc::default(),
            namespace_subscription_gate: Arc::default(),
            ended_by_namespace_unsubscribe: Arc::default(),
            publishes: Arc::default(),
            new_group_requests: Arc::default(),
            forward_updates: Arc::default(),
            forward_update_gate: Arc::default(),
            publish_dones: Arc::default(),
        }
    }
}

impl RecordedControlMessages {
    pub(crate) fn pause_receiver_creation(&self) -> oneshot::Sender<()> {
        let (sender, receiver) = oneshot::channel();
        *self.receiver_gate.lock().unwrap() = Some(receiver);
        sender
    }

    pub(crate) fn script_receiver_creation(&self) -> oneshot::Sender<ReceiverCreation> {
        let (sender, receiver) = oneshot::channel();
        *self.receiver_script.lock().unwrap() = Some(receiver);
        sender
    }

    pub(crate) fn send_event(&self, event: MoqtSessionEvent) {
        self.event_sender
            .send(Ok(event))
            .expect("the mock session owns the event receiver");
    }

    pub(crate) fn fail_event_stream(&self) {
        self.event_sender
            .send(Err(anyhow::anyhow!("session event stream failed")))
            .expect("the mock session owns the event receiver");
    }

    pub(crate) fn hold_unsubscribes(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.unsubscribe_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Every later Forward State update waits for a permit.
    pub(crate) fn hold_forward_updates(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.forward_update_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// The Forward States sent, held ones included.
    pub(crate) fn forward_updates(&self) -> Vec<bool> {
        self.forward_updates.lock().unwrap().clone()
    }

    pub(crate) fn unsubscribed_request_ids(&self) -> Vec<u64> {
        self.unsubscribed_request_ids.lock().unwrap().clone()
    }

    pub(crate) fn feed_streams(&self) -> mpsc::UnboundedSender<Box<dyn StreamReceiver>> {
        let (stream_sender, stream_receiver) = mpsc::unbounded_channel();
        *self.stream_source.lock().unwrap() = Some(stream_receiver);
        stream_sender
    }

    pub(crate) fn data_receivers(&self) -> Vec<u64> {
        self.data_receivers.lock().unwrap().clone()
    }

    pub(crate) fn ingests_stopped(&self) -> Vec<u64> {
        self.ingests_stopped.lock().unwrap().clone()
    }

    pub(crate) async fn wait_ingest_started(&self, request_id: u64) {
        wait_until(|| self.data_receivers().contains(&request_id))
            .await
            .unwrap_or_else(|_| panic!("ingest of request {request_id} never started"));
    }

    pub(crate) async fn wait_ingest_stopped(&self, request_id: u64) {
        wait_until(|| self.ingests_stopped().contains(&request_id))
            .await
            .unwrap_or_else(|_| panic!("ingest of request {request_id} never stopped"));
    }

    pub(crate) fn fetch_senders_opened(&self) -> Vec<u64> {
        self.fetch_senders_opened.lock().unwrap().clone()
    }

    /// All that the last FETCH response opened on this session sent, once it
    /// ended.
    pub(crate) async fn fetch_response(&self) -> Vec<FetchSent> {
        let mut sent = self
            .fetch_response
            .lock()
            .unwrap()
            .take()
            .expect("no FETCH response was opened");
        let mut response = Vec::new();
        while let Some(sent) = sent.recv().await {
            response.push(sent);
        }
        response
    }

    pub(crate) fn fetch_fill_timeouts(&self) -> Vec<Option<std::time::Duration>> {
        self.fetch_fill_timeouts.lock().unwrap().clone()
    }

    pub(crate) async fn wait_for_upstream_fetch(&self) {
        wait_until_within(UPSTREAM_FETCH_WAIT, || {
            !self.fetch_fill_timeouts().is_empty()
        })
        .await
        .unwrap_or_else(|_| panic!("the upstream FETCH never arrived"));
    }

    pub(crate) async fn wait_for_upstream_cancel(&self) {
        wait_until_within(UPSTREAM_FETCH_WAIT, || {
            !self.fetch_cancelled_request_ids.lock().unwrap().is_empty()
        })
        .await
        .unwrap_or_else(|_| panic!("the upstream FETCH_CANCEL never arrived"));
    }

    pub(crate) fn new_group_requests(&self) -> Vec<u64> {
        self.new_group_requests.lock().unwrap().clone()
    }

    pub(crate) fn subscribed_track_names(&self) -> Vec<String> {
        self.subscribed_track_names.lock().unwrap().clone()
    }

    pub(crate) fn closes(&self) -> Vec<(TerminationErrorCode, String)> {
        self.closes.lock().unwrap().clone()
    }

    pub(crate) fn go_aways(&self) -> Vec<String> {
        self.go_aways.lock().unwrap().clone()
    }

    /// Makes `go_away` record its URI and never return.
    pub(crate) fn hold_go_away(&self) {
        self.holds_go_away
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn publish_namespaces(&self) -> Vec<String> {
        self.announcements_with_prefix("publish ")
    }

    pub(crate) fn publish_namespace_dones(&self) -> Vec<String> {
        self.announcements_with_prefix("done ")
    }

    fn announcements_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.namespace_announcements
            .lock()
            .unwrap()
            .iter()
            .filter_map(|announcement| announcement.strip_prefix(prefix))
            .map(str::to_string)
            .collect()
    }

    pub(crate) fn namespace_announcements(&self) -> Vec<String> {
        self.namespace_announcements.lock().unwrap().clone()
    }

    pub(crate) fn refuse_namespace_subscriptions(&self) {
        self.refuses_namespace_subscriptions
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn hold_namespace_subscriptions(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.namespace_subscription_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(crate) fn end_on_namespace_unsubscribe(&self, request_ids: &[u64]) {
        *self.ended_by_namespace_unsubscribe.lock().unwrap() = request_ids.to_vec();
    }

    pub(crate) fn namespace_subscriptions(&self) -> Vec<String> {
        self.namespace_subscriptions.lock().unwrap().clone()
    }

    pub(crate) fn publishes(&self) -> Vec<SentPublish> {
        self.publishes.lock().unwrap().clone()
    }

    pub(crate) fn publish_dones(&self) -> Vec<(u64, PublishDoneReason)> {
        self.publish_dones.lock().unwrap().clone()
    }
}

#[derive(Clone)]
enum SubscribeAnswer {
    SubscribeOk(Arc<dyn Fn() -> ContentExists + Send + Sync>),
    SubscribeOkAfter(Arc<tokio::sync::Notify>),
    Refuse(RequestErrorCode),
    RefuseAfter(Arc<tokio::sync::Notify>, RequestErrorCode),
    Fail(Arc<dyn Fn() -> moqt::RequestFailure + Send + Sync>),
    Never,
    SubscribeOkWithDynamicGroups,
}

#[derive(Clone)]
pub(crate) enum FetchAnswer {
    Never,
    Refuse(RequestErrorCode),
    FetchOk,
    /// FETCH_OK with this End Location instead of the requested one.
    FetchOkEnding(moqt::object::Location),
    FetchOkAfter(Arc<tokio::sync::Notify>),
    Respond(Vec<moqt::fetch::Fetch>),
    RespondWithPreference(Vec<moqt::fetch::Fetch>),
    Malformed(moqt::object::MalformedTrackError),
}

type PublishAnswer = Arc<dyn Fn() -> Result<bool, moqt::RequestFailure> + Send + Sync>;

pub(crate) struct MockUpstreamSession {
    recorded: RecordedControlMessages,
    answer_subscribe: Option<SubscribeAnswer>,
    answer_fetch: FetchAnswer,
    transport_stats: moqt::TransportStats,
    answer_publish: Option<PublishAnswer>,
    publish_namespace_gate: Option<Arc<tokio::sync::Semaphore>>,
    publish_namespace_delay: Option<Arc<tokio::sync::Semaphore>>,
}

impl MockUpstreamSession {
    pub(crate) fn new(recorded: RecordedControlMessages) -> Self {
        Self {
            recorded,
            answer_subscribe: None,
            answer_fetch: FetchAnswer::Never,
            transport_stats: moqt::TransportStats::default(),
            answer_publish: None,
            publish_namespace_gate: None,
            publish_namespace_delay: None,
        }
    }
}

pub(crate) fn mock_session_with_transport_stats(
    transport_stats: moqt::TransportStats,
) -> Box<dyn Session> {
    Box::new(MockUpstreamSession {
        transport_stats,
        ..MockUpstreamSession::new(RecordedControlMessages::default())
    })
}

pub(crate) fn mock_session() -> (Arc<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session: Arc<dyn Session> = Arc::new(MockUpstreamSession::new(recorded.clone()));
    (session, recorded)
}

pub(crate) async fn session_repository_with_upstream_session(
    session_id: SessionId,
) -> (
    Arc<tokio::sync::Mutex<SessionRepository>>,
    RecordedControlMessages,
) {
    session_repository_with_upstream_session_token(session_id, VerifiedToken::full_access()).await
}

pub(crate) fn mock_new_session(
    session_id: SessionId,
    verified_token: VerifiedToken,
) -> (NewSession, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let new_session = NewSession {
        session_id,
        session: Box::new(MockUpstreamSession::new(recorded.clone())),
        session_span: tracing::Span::none(),
        peer: SessionPeer::Client,
        verified_token,
    };
    (new_session, recorded)
}

pub(crate) async fn session_repository_with_upstream_session_token(
    session_id: SessionId,
    verified_token: VerifiedToken,
) -> (
    Arc<tokio::sync::Mutex<SessionRepository>>,
    RecordedControlMessages,
) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession::new(recorded.clone()));
    let repository = session_repository_with_session(session_id, session, verified_token).await;
    (repository, recorded)
}

pub(crate) fn mock_session_answering_subscribe(
    answer_subscribe: impl Fn() -> ContentExists + Send + Sync + 'static,
) -> Box<dyn Session> {
    recorded_session_answering_subscribe(answer_subscribe).0
}

pub(crate) fn recorded_session_answering_subscribe(
    answer_subscribe: impl Fn() -> ContentExists + Send + Sync + 'static,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::SubscribeOk(Arc::new(answer_subscribe))),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn recorded_session_answering_subscribe_after(
    gate: Arc<tokio::sync::Notify>,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::SubscribeOkAfter(gate)),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn recorded_session_refusing_subscribe_after(
    gate: Arc<tokio::sync::Notify>,
    code: RequestErrorCode,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::RefuseAfter(gate, code)),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn recorded_session_with_dynamic_groups() -> (Box<dyn Session>, RecordedControlMessages)
{
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::SubscribeOkWithDynamicGroups),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn mock_session_refusing_subscribe(code: RequestErrorCode) -> Box<dyn Session> {
    recorded_session_refusing_subscribe(code).0
}

pub(crate) fn recorded_session_refusing_subscribe(
    code: RequestErrorCode,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::Refuse(code)),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn mock_session_failing_subscribe(
    failure: impl Fn() -> moqt::RequestFailure + Send + Sync + 'static,
) -> Box<dyn Session> {
    Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::Fail(Arc::new(failure))),
        ..MockUpstreamSession::new(RecordedControlMessages::default())
    })
}

pub(crate) fn mock_session_never_answering_subscribe() -> Box<dyn Session> {
    Box::new(MockUpstreamSession {
        answer_subscribe: Some(SubscribeAnswer::Never),
        ..MockUpstreamSession::new(RecordedControlMessages::default())
    })
}

pub(crate) fn recorded_session_answering_fetch(
    answer_fetch: FetchAnswer,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_fetch,
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn mock_session_answering_fetch(answer_fetch: FetchAnswer) -> Box<dyn Session> {
    Box::new(MockUpstreamSession {
        answer_fetch,
        ..MockUpstreamSession::new(RecordedControlMessages::default())
    })
}

pub(crate) fn mock_session_answering_publish(
    answer_publish: impl Fn() -> Result<bool, moqt::RequestFailure> + Send + Sync + 'static,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        answer_publish: Some(Arc::new(answer_publish)),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn recorded_session_holding_publish_namespace(
    gate: Arc<tokio::sync::Semaphore>,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        publish_namespace_gate: Some(gate),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) fn recorded_session_delaying_publish_namespace(
    delay: Arc<tokio::sync::Semaphore>,
) -> (Box<dyn Session>, RecordedControlMessages) {
    let recorded = RecordedControlMessages::default();
    let session = Box::new(MockUpstreamSession {
        publish_namespace_delay: Some(delay),
        ..MockUpstreamSession::new(recorded.clone())
    });
    (session, recorded)
}

pub(crate) async fn session_repository_with_session(
    session_id: SessionId,
    session: Box<dyn Session>,
    verified_token: VerifiedToken,
) -> Arc<tokio::sync::Mutex<SessionRepository>> {
    session_repository_with_sessions(vec![(session_id, session)], verified_token).await
}

pub(crate) async fn session_repository_with_sessions(
    sessions: Vec<(SessionId, Box<dyn Session>)>,
    verified_token: VerifiedToken,
) -> Arc<tokio::sync::Mutex<SessionRepository>> {
    let (mut repository, _session_added_receiver) = session_repository();
    for (session_id, session) in sessions {
        repository.add(NewSession {
            session_id,
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: verified_token.clone(),
        });
    }
    Arc::new(tokio::sync::Mutex::new(repository))
}

pub(crate) async fn add_recorded_relay_session(
    repository: &tokio::sync::Mutex<SessionRepository>,
    session_id: SessionId,
) -> RecordedControlMessages {
    let recorded = RecordedControlMessages::default();
    repository.lock().await.add(NewSession {
        session_id,
        session: Box::new(MockUpstreamSession::new(recorded.clone())),
        session_span: tracing::Span::none(),
        peer: SessionPeer::Relay,
        verified_token: VerifiedToken::full_access(),
    });
    recorded
}

pub(crate) fn session_repository_with_session_and_mailbox(
    session_id: SessionId,
    session: Box<dyn Session>,
    verified_token: VerifiedToken,
) -> (
    Arc<tokio::sync::Mutex<SessionRepository>>,
    mpsc::UnboundedReceiver<SessionEvent>,
) {
    let (repository, mut mailbox_receivers) =
        session_repository_with_sessions_and_mailboxes(vec![(session_id, session)], verified_token);
    (repository, mailbox_receivers.remove(0))
}

pub(crate) fn session_repository_with_sessions_and_mailboxes(
    sessions: Vec<(SessionId, Box<dyn Session>)>,
    verified_token: VerifiedToken,
) -> (
    Arc<tokio::sync::Mutex<SessionRepository>>,
    Vec<mpsc::UnboundedReceiver<SessionEvent>>,
) {
    let (mut repository, mut session_added_receiver) = session_repository();
    let mut mailbox_receivers = Vec::new();
    for (session_id, session) in sessions {
        repository.add(NewSession {
            session_id,
            session,
            session_span: tracing::Span::none(),
            peer: SessionPeer::Client,
            verified_token: verified_token.clone(),
        });
        mailbox_receivers.push(
            session_added_receiver
                .try_recv()
                .expect("add announces the session")
                .mailbox_receiver,
        );
    }
    (
        Arc::new(tokio::sync::Mutex::new(repository)),
        mailbox_receivers,
    )
}

pub(crate) fn session_repository_with_upstream_session_and_mailbox(
    session_id: SessionId,
) -> (
    Arc<tokio::sync::Mutex<SessionRepository>>,
    RecordedControlMessages,
    mpsc::UnboundedReceiver<SessionEvent>,
) {
    let recorded = RecordedControlMessages::default();
    let (repository, mailbox_receiver) = session_repository_with_session_and_mailbox(
        session_id,
        Box::new(MockUpstreamSession::new(recorded.clone())),
        VerifiedToken::full_access(),
    );
    (repository, recorded, mailbox_receiver)
}

pub(crate) fn session_repository() -> (SessionRepository, mpsc::UnboundedReceiver<SessionAdded>) {
    let (session_added_sender, session_added_receiver) = mpsc::unbounded_channel();
    (
        SessionRepository::new(session_added_sender),
        session_added_receiver,
    )
}

pub(crate) fn detached_session_repository() -> SessionRepository {
    session_repository().0
}

pub(crate) async fn wait_until(
    condition: impl FnMut() -> bool,
) -> Result<(), tokio::time::error::Elapsed> {
    wait_until_within(std::time::Duration::from_secs(1), condition).await
}

async fn wait_until_within(
    limit: std::time::Duration,
    mut condition: impl FnMut() -> bool,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(limit, async {
        while !condition() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
}

struct RecordingStreamFactory {
    request_id: u64,
    recorded: RecordedControlMessages,
    source: Option<StreamSource>,
}

impl DataReceiver for RecordingStreamFactory {
    fn next(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<UpstreamData>, moqt::object::MalformedTrackError>> {
        Box::pin(async move {
            match &mut self.source {
                Some(source) => Ok(source.recv().await.map(UpstreamData::Subgroup)),
                None => std::future::pending().await,
            }
        })
    }

    fn compares_duplicate_status(&self) -> bool {
        true
    }
}

impl Drop for RecordingStreamFactory {
    fn drop(&mut self) {
        self.recorded
            .ingests_stopped
            .lock()
            .unwrap()
            .push(self.request_id);
    }
}

pub(crate) fn runner_stopped(
    runner_stop_receiver: &mut oneshot::Receiver<PublishDoneReason>,
) -> bool {
    matches!(
        runner_stop_receiver.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    )
}

impl Session for MockUpstreamSession {
    fn as_publisher(&self) -> Box<dyn Publisher> {
        Box::new(MockUpstreamPublisher {
            recorded: self.recorded.clone(),
            answer_publish: self.answer_publish.clone(),
            publish_namespace_gate: self.publish_namespace_gate.clone(),
            publish_namespace_delay: self.publish_namespace_delay.clone(),
        })
    }

    fn as_subscriber(&self) -> Box<dyn Subscriber> {
        Box::new(MockUpstreamSubscriber {
            recorded: self.recorded.clone(),
            answer_subscribe: self.answer_subscribe.clone(),
            answer_fetch: self.answer_fetch.clone(),
        })
    }

    fn receive_moqt_session_event(&self) -> BoxFuture<'_, anyhow::Result<MoqtSessionEvent>> {
        Box::pin(async move {
            self.recorded
                .event_receiver
                .lock()
                .await
                .recv()
                .await
                .expect("the session's RecordedControlMessages holds the event sender")
        })
    }

    fn close(&self, code: TerminationErrorCode, reason: &str) {
        self.recorded
            .closes
            .lock()
            .unwrap()
            .push((code, reason.to_string()));
    }

    fn go_away(&self, new_session_uri: String) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.recorded.go_aways.lock().unwrap().push(new_session_uri);
            if self
                .recorded
                .holds_go_away
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }

    fn transport_stats(&self) -> moqt::TransportStats {
        self.transport_stats
    }

    fn transport_addresses(&self) -> moqt::server::TransportAddresses {
        moqt::server::TransportAddresses::default()
    }

    fn version(&self) -> moqt::Version {
        moqt::Version::Draft18
    }

    fn cleaned_peer_implementation(&self) -> Option<String> {
        Some("mock-peer/1.0.0".to_string())
    }

    fn url_scheme(&self) -> &'static str {
        "moqt"
    }
}

struct MockUpstreamPublisher {
    recorded: RecordedControlMessages,
    answer_publish: Option<PublishAnswer>,
    publish_namespace_gate: Option<Arc<tokio::sync::Semaphore>>,
    publish_namespace_delay: Option<Arc<tokio::sync::Semaphore>>,
}

impl Publisher for MockUpstreamPublisher {
    fn send_publish_namespace(
        &self,
        namespaces: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<PublishNamespaceResponse>> {
        Box::pin(async move {
            if let Some(delay) = &self.publish_namespace_delay {
                delay.acquire().await?.forget();
            }
            self.recorded
                .namespace_announcements
                .lock()
                .unwrap()
                .push(format!("publish {}", ns_path(&namespaces)));
            if let Some(gate) = &self.publish_namespace_gate {
                gate.acquire().await?.forget();
            }
            Ok(Box::pin(std::future::pending()) as PublishNamespaceResponse)
        })
    }

    fn send_subscribed_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Option<PublishNamespaceResponse>>> {
        Box::pin(async move { self.send_publish_namespace(namespace).await.map(Some) })
    }

    fn send_publish_namespace_done(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.recorded
                .namespace_announcements
                .lock()
                .unwrap()
                .push(format!("done {}", ns_path(&namespace)));
            Ok(())
        })
    }

    fn send_publish(
        &self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        content_exists: ContentExists,
        track_properties: TrackProperties,
        forward: bool,
    ) -> BoxFuture<'_, Result<DownstreamSubscription, moqt::RequestFailure>> {
        Box::pin(async move {
            self.recorded.publishes.lock().unwrap().push(SentPublish {
                track_namespace: track_namespace.clone(),
                track_name: track_name.clone(),
                content_exists,
                track_properties,
                forward,
            });
            let Some(answer_publish) = &self.answer_publish else {
                return std::future::pending().await;
            };
            let forward = answer_publish()?;
            Ok(DownstreamSubscription::from(
                moqt::Subscription::PublisherInitiated(moqt::PublisherInitiatedSubscription {
                    request_id: PUBLISH_REQUEST_ID,
                    track_namespace,
                    track_name,
                    track_alias: PUBLISH_TRACK_ALIAS,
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
        _stream_count: u64,
        error_reason: String,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.recorded.publish_dones.lock().unwrap().push((
                subscription.request_id(),
                PublishDoneReason {
                    status_code,
                    error_reason,
                },
            ));
            Ok(())
        })
    }

    fn mixes_forwarding_preferences(&self) -> bool {
        true
    }

    fn new_stream_factory(
        &self,
        _downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory> {
        unimplemented!("not used by MockUpstreamSession tests")
    }

    fn new_datagram(
        &self,
        _downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender> {
        unimplemented!("not used by MockUpstreamSession tests")
    }

    fn new_fetch_sender(
        &self,
        request_id: u64,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn FetchSender>>> {
        Box::pin(async move {
            self.recorded
                .fetch_senders_opened
                .lock()
                .unwrap()
                .push(request_id);
            let (sender, sent) = MockFetchSender::new(UnknownRangeDraft::Draft18);
            *self.recorded.fetch_response.lock().unwrap() = Some(sent);
            Ok(Box::new(sender) as Box<dyn FetchSender>)
        })
    }
}

fn refused(code: RequestErrorCode) -> moqt::RequestFailure {
    moqt::RequestFailure::Rejected {
        request_id: 1,
        code,
        reason: "refused".to_string(),
    }
}

struct MockUpstreamSubscriber {
    recorded: RecordedControlMessages,
    answer_subscribe: Option<SubscribeAnswer>,
    answer_fetch: FetchAnswer,
}

impl Subscriber for MockUpstreamSubscriber {
    fn send_subscribe(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        _option: moqt::subscribe::SubscribeOption,
    ) -> BoxFuture<'_, Result<UpstreamSubscription, moqt::RequestFailure>> {
        Box::pin(async move {
            self.recorded
                .subscribed_track_names
                .lock()
                .unwrap()
                .push(track_name.to_str().unwrap_or_default().to_string());
            let content_exists = match &self.answer_subscribe {
                Some(SubscribeAnswer::SubscribeOk(answer_subscribe)) => answer_subscribe(),
                Some(SubscribeAnswer::SubscribeOkAfter(gate)) => {
                    gate.notified().await;
                    ContentExists::False
                }
                Some(SubscribeAnswer::Refuse(code)) => return Err(refused(*code)),
                Some(SubscribeAnswer::RefuseAfter(gate, code)) => {
                    gate.notified().await;
                    return Err(refused(*code));
                }
                Some(SubscribeAnswer::Fail(failure)) => return Err(failure()),
                Some(SubscribeAnswer::Never) => std::future::pending().await,
                Some(SubscribeAnswer::SubscribeOkWithDynamicGroups) => ContentExists::False,
                None => unimplemented!("not used by MockUpstreamSession tests"),
            };
            let mut track_properties = TrackProperties::default();
            if matches!(
                self.answer_subscribe,
                Some(SubscribeAnswer::SubscribeOkWithDynamicGroups)
            ) {
                track_properties.set_dynamic_groups(true);
            }
            Ok(UpstreamSubscription::from(
                moqt::Subscription::SubscriberInitiated(moqt::SubscriberInitiatedSubscription {
                    request_id: 1,
                    track_namespace,
                    track_name,
                    track_alias: 0,
                    expires: Duration::ZERO,
                    group_order: GroupOrder::Ascending,
                    subscriber_priority: 128,
                    forward: true,
                    content_exists,
                    filter_type: FilterType::LargestObject,
                    track_properties,
                    last_update: moqt::LastSubscribeUpdate::default(),
                    end: moqt::SubscriptionEnd::default(),
                }),
            ))
        })
    }

    fn send_unsubscribe<'a>(
        &'a self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.recorded
                .unsubscribed_request_ids
                .lock()
                .unwrap()
                .push(subscription.request_id());
            let gate = self.recorded.unsubscribe_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(())
        })
    }

    fn send_new_group_request<'a>(
        &'a self,
        _subscription: &'a UpstreamSubscription,
        new_group_request: u64,
    ) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            self.recorded
                .new_group_requests
                .lock()
                .unwrap()
                .push(new_group_request);
            Ok(true)
        })
    }

    fn send_forward_update<'a>(
        &'a self,
        _subscription: &'a UpstreamSubscription,
        forward: bool,
    ) -> BoxFuture<'a, anyhow::Result<UpdateAnswered>> {
        Box::pin(async move {
            self.recorded.forward_updates.lock().unwrap().push(forward);
            let gate = self.recorded.forward_update_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await?.forget();
            }
            Ok(Box::pin(std::future::ready(Ok(None))) as UpdateAnswered)
        })
    }

    fn send_subscribe_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let gate = self
                .recorded
                .namespace_subscription_gate
                .lock()
                .unwrap()
                .clone();
            if let Some(gate) = gate {
                gate.acquire().await?.forget();
            }
            self.recorded
                .namespace_subscriptions
                .lock()
                .unwrap()
                .push(format!("subscribe {}", ns_path(&namespace)));
            if self
                .recorded
                .refuses_namespace_subscriptions
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("SUBSCRIBE_NAMESPACE refused");
            }
            Ok(())
        })
    }

    fn send_unsubscribe_namespace(
        &self,
        namespace: TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Vec<u64>>> {
        Box::pin(async move {
            self.recorded
                .namespace_subscriptions
                .lock()
                .unwrap()
                .push(format!("unsubscribe {}", ns_path(&namespace)));
            Ok(std::mem::take(
                &mut *self.recorded.ended_by_namespace_unsubscribe.lock().unwrap(),
            ))
        })
    }

    fn create_data_receiver<'a>(
        &'a mut self,
        subscription: &'a UpstreamSubscription,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn DataReceiver>>> {
        Box::pin(async move {
            let script = self.recorded.receiver_script.lock().unwrap().take();
            if let Some(script) = script {
                return script.await?();
            }
            let gate = self.recorded.receiver_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await?;
            }
            let request_id = subscription.request_id();
            self.recorded
                .data_receivers
                .lock()
                .unwrap()
                .push(request_id);
            let source = self.recorded.stream_source.lock().unwrap().take();
            Ok(Box::new(RecordingStreamFactory {
                request_id,
                recorded: self.recorded.clone(),
                source,
            }))
        })
    }

    fn send_fetch(
        &mut self,
        _track_namespace: TrackNamespace,
        _track_name: TrackName,
        _start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        option: moqt::fetch::FetchOption,
    ) -> BoxFuture<'_, Result<moqt::fetch::FetchHandle, moqt::RequestFailure>> {
        Box::pin(async move {
            self.recorded
                .fetch_fill_timeouts
                .lock()
                .unwrap()
                .push(option.fill_timeout);
            if let FetchAnswer::FetchOkAfter(answered) = &self.answer_fetch {
                answered.notified().await;
            }
            let end_location = match self.answer_fetch {
                FetchAnswer::FetchOkEnding(ending) => ending,
                _ => end_location,
            };
            match self.answer_fetch {
                FetchAnswer::Never => std::future::pending().await,
                FetchAnswer::Refuse(code) => Err(moqt::RequestFailure::Rejected {
                    request_id: 0,
                    code,
                    reason: "refused".to_string(),
                }),
                FetchAnswer::FetchOk
                | FetchAnswer::FetchOkEnding(_)
                | FetchAnswer::FetchOkAfter(_)
                | FetchAnswer::Respond(_)
                | FetchAnswer::RespondWithPreference(_)
                | FetchAnswer::Malformed(_) => Ok(moqt::fetch::FetchHandle {
                    request_id: 0,
                    group_order: GroupOrder::Ascending,
                    end_of_track: false,
                    end_location,
                    track_properties: TrackProperties::default(),
                    remainder: None,
                }),
            }
        })
    }

    fn create_fetch_receiver<'a>(
        &'a mut self,
        _handle: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn UpstreamFetchReceiver>>> {
        Box::pin(async move {
            let receiver: Box<dyn UpstreamFetchReceiver> = match &self.answer_fetch {
                FetchAnswer::Respond(response) => Box::new(ScriptedFetchReceiver {
                    response: response.clone().into(),
                    carries_forwarding_preference: false,
                }),
                FetchAnswer::RespondWithPreference(response) => Box::new(ScriptedFetchReceiver {
                    response: response.clone().into(),
                    carries_forwarding_preference: true,
                }),
                FetchAnswer::Malformed(error) => Box::new(MalformedFetchReceiver(error.clone())),
                _ => Box::new(PendingFetchReceiver),
            };
            Ok(receiver)
        })
    }

    fn send_fetch_cancel<'a>(
        &'a self,
        fetch: &'a moqt::fetch::FetchHandle,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.recorded
                .fetch_cancelled_request_ids
                .lock()
                .unwrap()
                .push(fetch.request_id);
            Ok(())
        })
    }
}

struct PendingFetchReceiver;

struct MalformedFetchReceiver(moqt::object::MalformedTrackError);

impl UpstreamFetchReceiver for MalformedFetchReceiver {
    fn receive(
        &mut self,
    ) -> BoxFuture<'_, Result<moqt::fetch::Fetch, moqt::object::StreamReceiveError>> {
        Box::pin(async move {
            Err(moqt::object::StreamReceiveError::MalformedTrack(
                self.0.clone(),
            ))
        })
    }

    fn carries_forwarding_preference(&self) -> bool {
        false
    }

    fn compares_duplicate_status(&self) -> bool {
        true
    }
}

struct ScriptedFetchReceiver {
    response: std::collections::VecDeque<moqt::fetch::Fetch>,
    carries_forwarding_preference: bool,
}

impl UpstreamFetchReceiver for ScriptedFetchReceiver {
    fn receive(
        &mut self,
    ) -> BoxFuture<'_, Result<moqt::fetch::Fetch, moqt::object::StreamReceiveError>> {
        Box::pin(async move {
            match self.response.pop_front() {
                Some(fetched) => Ok(fetched),
                None => std::future::pending().await,
            }
        })
    }

    fn carries_forwarding_preference(&self) -> bool {
        self.carries_forwarding_preference
    }

    fn compares_duplicate_status(&self) -> bool {
        !self.carries_forwarding_preference
    }
}

impl UpstreamFetchReceiver for PendingFetchReceiver {
    fn receive(
        &mut self,
    ) -> BoxFuture<'_, Result<moqt::fetch::Fetch, moqt::object::StreamReceiveError>> {
        Box::pin(async move { std::future::pending().await })
    }

    fn carries_forwarding_preference(&self) -> bool {
        false
    }

    fn compares_duplicate_status(&self) -> bool {
        true
    }
}

#[derive(Clone)]
pub(crate) struct MockSubscribeHandler {
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) forward: bool,
    pub(crate) understands_track_properties: bool,
    pub(crate) subscribe_ok_unencodable: bool,
    pub(crate) subscribe_oks: Arc<Mutex<Vec<TrackProperties>>>,
    pub(crate) subscribe_errors: Arc<Mutex<Vec<RequestErrorCode>>>,
    pub(crate) subscribe_ok_expires: Arc<Mutex<Vec<Duration>>>,
    pub(crate) on_allocate_track_alias: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) trace_context: Option<moqt::TraceContext>,
    pub(crate) cancelled: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) rendezvous_timeout: Option<std::time::Duration>,
    pub(crate) new_group_request: Option<u64>,
}

impl Default for MockSubscribeHandler {
    fn default() -> Self {
        Self {
            track_namespace: ns("ns"),
            forward: true,
            understands_track_properties: true,
            subscribe_ok_unencodable: false,
            subscribe_oks: Arc::default(),
            subscribe_errors: Arc::default(),
            subscribe_ok_expires: Arc::default(),
            on_allocate_track_alias: None,
            trace_context: None,
            cancelled: Arc::default(),
            rendezvous_timeout: None,
            new_group_request: None,
        }
    }
}

impl SubscribeHandler for MockSubscribeHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        self.trace_context.as_ref()
    }
    fn subscribe_id(&self) -> u64 {
        100
    }

    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_namespace
    }

    fn track_name(&self) -> &TrackName {
        static TRACK_NAME: LazyLock<TrackName> = LazyLock::new(|| TrackName::from("track"));
        &TRACK_NAME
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
        self.new_group_request
    }

    fn delivery_timeout(&self) -> Option<Duration> {
        None
    }

    fn rendezvous_timeout(&self) -> Option<std::time::Duration> {
        self.rendezvous_timeout
    }

    fn cancelled(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn allocate_track_alias(&self) -> u64 {
        if let Some(hook) = &self.on_allocate_track_alias {
            hook();
        }
        0
    }

    fn understands(&self, _track_properties: &TrackProperties) -> bool {
        self.understands_track_properties
    }

    fn ok_with_track_alias(
        &self,
        _track_alias: u64,
        expires: Duration,
        _content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if !self.understands_track_properties {
                self.subscribe_errors
                    .lock()
                    .unwrap()
                    .push(RequestErrorCode::UnsupportedExtension);
                anyhow::bail!("the subscriber's draft cannot carry the track's properties");
            }
            if self.subscribe_ok_unencodable {
                self.subscribe_errors
                    .lock()
                    .unwrap()
                    .push(RequestErrorCode::InternalError);
                anyhow::bail!("SUBSCRIBE_OK cannot be encoded");
            }
            self.subscribe_ok_expires.lock().unwrap().push(expires);
            self.subscribe_oks.lock().unwrap().push(track_properties);
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.subscribe_errors.lock().unwrap().push(code);
            Ok(())
        })
    }

    fn to_downstream_subscription(&self, _track_alias: u64) -> DownstreamSubscription {
        make_subscription(FilterType::LargestObject)
    }
}

#[derive(Clone)]
pub(crate) struct MockFetchHandler {
    pub(crate) fetch_params: moqt::fetch::FetchParams,
    pub(crate) fill_timeout: Option<std::time::Duration>,
    pub(crate) marks_unknown_ranges: bool,
    pub(crate) understands_track_properties: bool,
    pub(crate) joining_rule:
        fn(moqt::fetch::JoinedSubscription) -> Result<(), moqt::fetch::JoiningFetchRefusal>,
    pub(crate) fetch_oks: Arc<Mutex<Vec<TrackProperties>>>,
    pub(crate) errors: Arc<Mutex<Vec<RequestErrorCode>>>,
    pub(crate) oks: Arc<Mutex<Vec<moqt::object::Location>>>,
}

impl MockFetchHandler {
    pub(crate) fn fetching(fetch_params: moqt::fetch::FetchParams) -> Self {
        Self {
            fetch_params,
            fill_timeout: None,
            marks_unknown_ranges: false,
            understands_track_properties: true,
            joining_rule: |_| Ok(()),
            fetch_oks: Arc::default(),
            errors: Arc::default(),
            oks: Arc::default(),
        }
    }
}

impl Default for MockFetchHandler {
    fn default() -> Self {
        Self::fetching(moqt::fetch::FetchParams::Standalone {
            track_namespace: ns("ns"),
            track_name: TrackName::from("track"),
            start_location: moqt::object::Location {
                group_id: 0,
                object_id: 0,
            },
            end_location: moqt::object::Location {
                group_id: 1,
                object_id: 0,
            },
        })
    }
}

impl FetchHandler for MockFetchHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }
    fn request_id(&self) -> u64 {
        0
    }

    fn group_order(&self) -> GroupOrder {
        GroupOrder::Ascending
    }

    fn fetch_params(&self) -> moqt::fetch::FetchParams {
        self.fetch_params.clone()
    }

    fn fill_timeout(&self) -> Option<std::time::Duration> {
        self.fill_timeout
    }

    fn marks_unknown_ranges(&self) -> bool {
        self.marks_unknown_ranges
    }

    fn understands(&self, _track_properties: &TrackProperties) -> bool {
        self.understands_track_properties
    }

    fn check_joining(
        &self,
        subscription: moqt::fetch::JoinedSubscription,
    ) -> Result<(), moqt::fetch::JoiningFetchRefusal> {
        (self.joining_rule)(subscription)
    }

    fn ok(
        &self,
        _end_of_track: bool,
        end_location: moqt::object::Location,
        track_properties: TrackProperties,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.oks.lock().unwrap().push(end_location);
            if !self.understands_track_properties {
                self.errors
                    .lock()
                    .unwrap()
                    .push(RequestErrorCode::UnsupportedExtension);
                anyhow::bail!("the fetcher's draft cannot carry the track's properties");
            }
            self.fetch_oks.lock().unwrap().push(track_properties);
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.errors.lock().unwrap().push(code);
            Ok(())
        })
    }
}

pub(crate) struct MockSubscribeUpdateHandler {
    subscription_request_id: u64,
    subscriber_priority: u8,
    forward: bool,
    filter: Option<FilterType>,
    draft: UpdateDraft,
    pub(crate) answers: Arc<Mutex<Vec<Option<moqt::object::Location>>>>,
}

#[derive(Clone, Copy)]
pub(crate) enum UpdateDraft {
    /// No answer, no widening (draft-14 §9.10).
    Draft14,
    /// REQUEST_OK with LARGEST_OBJECT, widening allowed (draft-18 §10.9.1).
    Draft18,
    Draft18TimedOut,
}

impl MockSubscribeUpdateHandler {
    pub(crate) fn new(
        draft: UpdateDraft,
        subscription_request_id: u64,
        forward: bool,
        filter: Option<FilterType>,
    ) -> Self {
        Self {
            subscription_request_id,
            subscriber_priority: 128,
            forward,
            filter,
            draft,
            answers: Arc::default(),
        }
    }

    pub(crate) fn with_subscriber_priority(self, subscriber_priority: u8) -> Self {
        Self {
            subscriber_priority,
            ..self
        }
    }
}

impl SubscribeUpdateHandler for MockSubscribeUpdateHandler {
    fn request_id(&self) -> u64 {
        0
    }

    fn subscription_request_id(&self) -> u64 {
        self.subscription_request_id
    }

    fn subscriber_priority(&self) -> u8 {
        self.subscriber_priority
    }

    fn forward(&self) -> bool {
        self.forward
    }

    fn filter(&self) -> Option<FilterType> {
        self.filter
    }

    fn new_group_request(&self) -> Option<u64> {
        None
    }

    fn may_widen(&self) -> bool {
        !matches!(self.draft, UpdateDraft::Draft14)
    }

    fn ok(&self, largest: Option<moqt::object::Location>) -> moqt::subscribe::UpdateAnswer {
        self.answers.lock().unwrap().push(largest);
        match self.draft {
            UpdateDraft::Draft14 => moqt::subscribe::UpdateAnswer::Accepted {
                largest_told: false,
            },
            UpdateDraft::Draft18 => moqt::subscribe::UpdateAnswer::Accepted { largest_told: true },
            UpdateDraft::Draft18TimedOut => moqt::subscribe::UpdateAnswer::Failed,
        }
    }
}

#[derive(Debug)]
pub(crate) struct MockPublishHandler {
    track_namespace: TrackNamespace,
    track_name: TrackName,
    track_alias: u64,
    forward: bool,
}

impl MockPublishHandler {
    pub(crate) fn new(track_namespace: &str, track_name: &str, track_alias: u64) -> Self {
        Self {
            track_namespace: ns(track_namespace),
            track_name: TrackName::from(track_name),
            track_alias,
            forward: true,
        }
    }

    pub(crate) fn on_demand(mut self) -> Self {
        self.forward = false;
        self
    }
}

impl PublishHandler for MockPublishHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }
    fn track_namespace(&self) -> &TrackNamespace {
        &self.track_namespace
    }

    fn track_name(&self) -> &TrackName {
        &self.track_name
    }

    fn track_alias(&self) -> u64 {
        self.track_alias
    }

    fn _group_order(&self) -> GroupOrder {
        GroupOrder::Ascending
    }

    fn _content_exists(&self) -> ContentExists {
        ContentExists::False
    }

    fn _forward(&self) -> bool {
        self.forward
    }

    fn subscription(&self) -> UpstreamSubscription {
        UpstreamSubscription::from(moqt::PublisherInitiatedSubscription {
            request_id: 0,
            track_namespace: self.track_namespace.clone(),
            track_name: self.track_name.clone(),
            track_alias: self.track_alias,
            group_order: GroupOrder::Ascending,
            content_exists: ContentExists::False,
            subscriber_priority: 0,
            forward: self.forward,
            filter_type: FilterType::LargestObject,
            delivery_timeout: None,
            new_group_request: None,
            track_properties: TrackProperties::default(),
            last_update: moqt::LastSubscribeUpdate::default(),
            end: moqt::SubscriptionEnd::default(),
        })
    }

    fn ok(&self, _forward: bool) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move { Ok(()) })
    }

    fn accept_data_receiver(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {})
    }

    fn error(
        &self,
        _code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move { Ok(()) })
    }
}

pub(crate) struct MockPublishNamespaceHandler {
    track_namespace: TrackNamespace,
    request_id: u64,
}

impl MockPublishNamespaceHandler {
    pub(crate) fn new(track_namespace: &str) -> Self {
        Self {
            track_namespace: ns(track_namespace),
            request_id: 0,
        }
    }

    pub(crate) fn with_request_id(self, request_id: u64) -> Self {
        Self { request_id, ..self }
    }
}

impl PublishNamespaceHandler for MockPublishNamespaceHandler {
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
        Box::pin(async move { Ok(()) })
    }

    fn error(
        &self,
        _code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move { Ok(()) })
    }
}

#[derive(Clone)]
pub(crate) struct MockSubscribeNamespaceUpdateHandler {
    pub(crate) track_namespace_prefix: TrackNamespace,
    pub(crate) new_track_namespace_prefix: TrackNamespace,
    pub(crate) interest: NamespaceInterest,
    pub(crate) request_id: u64,
    pub(crate) answers: Arc<Mutex<Vec<Option<RequestErrorCode>>>>,
    pub(crate) ok_answer: PrefixUpdateAnswer,
}

impl MockSubscribeNamespaceUpdateHandler {
    pub(crate) fn new(
        track_namespace_prefix: &str,
        new_track_namespace_prefix: &str,
        interest: NamespaceInterest,
    ) -> Self {
        Self {
            track_namespace_prefix: ns(track_namespace_prefix),
            new_track_namespace_prefix: ns(new_track_namespace_prefix),
            interest,
            request_id: 0,
            answers: Arc::default(),
            ok_answer: PrefixUpdateAnswer::Accepted,
        }
    }

    pub(crate) fn with_request_id(self, request_id: u64) -> Self {
        Self { request_id, ..self }
    }

    pub(crate) fn answers(&self) -> Vec<Option<RequestErrorCode>> {
        self.answers.lock().unwrap().clone()
    }
}

impl SubscribeNamespaceUpdateHandler for MockSubscribeNamespaceUpdateHandler {
    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.track_namespace_prefix
    }

    fn new_track_namespace_prefix(&self) -> &TrackNamespace {
        &self.new_track_namespace_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest
    }

    fn ok(&self) -> BoxFuture<'_, PrefixUpdateAnswer> {
        Box::pin(async move {
            self.answers.lock().unwrap().push(None);
            self.ok_answer
        })
    }

    fn error(&self, code: RequestErrorCode, _reason_phrase: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.answers.lock().unwrap().push(Some(code));
        })
    }
}

pub(crate) type SentMessages = Arc<Mutex<Vec<&'static str>>>;

#[derive(Clone)]
pub(crate) struct MockSubscribeNamespaceHandler {
    pub(crate) track_namespace_prefix: TrackNamespace,
    pub(crate) interest: NamespaceInterest,
    pub(crate) forward: bool,
    pub(crate) request_id: u64,
    pub(crate) sent: SentMessages,
    pub(crate) error_codes: Arc<Mutex<Vec<RequestErrorCode>>>,
}

impl MockSubscribeNamespaceHandler {
    pub(crate) fn new(track_namespace_prefix: &str) -> Self {
        Self {
            track_namespace_prefix: ns(track_namespace_prefix),
            interest: NamespaceInterest::NamespacesAndTracks,
            forward: true,
            request_id: 0,
            sent: SentMessages::default(),
            error_codes: Arc::default(),
        }
    }

    pub(crate) fn with_request_id(self, request_id: u64) -> Self {
        Self { request_id, ..self }
    }
}

impl SubscribeNamespaceHandler for MockSubscribeNamespaceHandler {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        None
    }

    fn request_id(&self) -> u64 {
        self.request_id
    }

    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.track_namespace_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.interest
    }

    fn forward(&self) -> bool {
        self.forward
    }

    fn ok(&self) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push("SUBSCRIBE_NAMESPACE_OK");
            Ok(())
        })
    }

    fn error(
        &self,
        code: RequestErrorCode,
        _reason_phrase: String,
    ) -> BoxFuture<'_, Result<(), moqt::TransportSendError>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push("SUBSCRIBE_NAMESPACE_ERROR");
            self.error_codes.lock().unwrap().push(code);
            Ok(())
        })
    }
}
