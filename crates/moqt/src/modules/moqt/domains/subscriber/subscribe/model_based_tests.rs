use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use bytes::BytesMut;
use futures::FutureExt;
use serde_json::Value;
use tokio::{io::ReadBuf, sync::Semaphore};
use tracing::Span;

use crate::{
    RequestFailure, Session, SessionEvent, Subscription,
    client::Subscription as ClientSubscription,
    modules::{
        executor,
        moqt::{
            domains::{
                connection::{Connection, Lineage, LogicalId, SinkState},
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver},
            },
            runtime::tasks::publish_done_expiry_task::PUBLISH_DONE_GRACE_PERIOD,
            version::{
                Version,
                draft18::{
                    Revision,
                    messages::{Message, decode_message, take_message},
                },
            },
        },
        test_support::{
            OpenSubgroup, SETTLED, connect_in_memory,
            connection_wrapper::ConnectionWrapper,
            in_memory_transports, next_event, open_subgroup,
            quint_replay::{Trace, action, boolean, tag, traces, uint, var},
            send_payload, settle,
            subscription_steps::SubscriptionStep,
            within,
        },
        transport::{
            read_error::ReadError,
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
            transport_receive_stream::TransportReceiveStream,
        },
    },
    object::{ContentExists, DataReceiver},
    publish::PublishDoneCode,
    subscribe::{SubscribeHandler, SubscribeOption, SubscribeUpdateHandler},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Peer {
    Answering,
    Serving,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    SubscribeOk,
    PublishDone(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Caller {
    Waiting,
    GotOk,
    Registered,
    Returned,
    Wrapped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    None,
    Unclaimed(u64),
    Claimed,
    Removed,
    Ended(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reader {
    Idle,
    Reading,
    NoReceiver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wait {
    count: u64,
    watch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expiry {
    Idle,
    Queued(u64),
    Looked(Wait),
    Waiting(Wait),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    Waiting,
    Resolved,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    peer: Peer,
    peer_streams: u64,
    in_flight: u64,
    control: Vec<Control>,
    task_blocked: bool,
    ok_in_channel: bool,
    caller: Caller,
    sink: SinkState,
    channel: Channel,
    reader: Reader,
    expiry: Expiry,
    carried_record: bool,
    forgotten: bool,
    pd_event: bool,
    pd_routed: bool,
    done: Done,
    routes_ended: bool,
    ended: bool,
    msg_after_end: bool,
    lost: bool,
}

struct ModelState {
    action: String,
    observed: Observed,
}

/// What the client's transport holds back until the driver releases it:
/// the peer's messages on the SUBSCRIBE request stream and its subgroup
/// streams.
#[derive(Debug)]
struct Gates {
    control: Mutex<ControlGate>,
    streams: Semaphore,
}

#[derive(Debug, Default)]
struct ControlGate {
    holding: bool,
    unsplit: BytesMut,
    held: VecDeque<BytesMut>,
    readable: BytesMut,
    finished: bool,
    /// The request stream task waits for a message.
    parked: bool,
    waker: Option<Waker>,
}

impl ControlGate {
    fn split(&mut self) {
        if !self.holding {
            let unsplit = self.unsplit.split();
            self.readable.extend_from_slice(&unsplit);
            return;
        }
        loop {
            let mut rest = self.unsplit.clone();
            if take_message(Revision::Draft18, &mut rest).is_err() {
                return;
            }
            let length = self.unsplit.len() - rest.len();
            self.held.push_back(self.unsplit.split_to(length));
        }
    }
}

impl Gates {
    fn new() -> Self {
        Self {
            control: Mutex::default(),
            streams: Semaphore::new(0),
        }
    }

    fn release_message(&self) -> Message {
        let mut gate = self.control.lock().unwrap();
        let message = gate.held.pop_front().expect("the peer wrote the message");
        let (message_type, payload) =
            take_message(Revision::Draft18, &mut message.clone()).unwrap();
        let decoded = decode_message(Revision::Draft18, message_type, payload).unwrap();
        gate.readable.extend_from_slice(&message);
        if let Some(waker) = gate.waker.take() {
            waker.wake();
        }
        decoded
    }

    fn holding(&self) -> bool {
        self.control.lock().unwrap().holding
    }
}

#[derive(Debug)]
struct GatedTransport {
    inner: BoxedConnection,
    gates: Arc<Gates>,
}

#[async_trait]
impl ConnectionWrapper for GatedTransport {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
    }

    /// The client opens one bidirectional stream, the SUBSCRIBE's.
    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.open_bi().await?;
        let receive = GatedControl {
            inner: receive,
            gates: self.gates.clone(),
        };
        Ok((send, Box::new(receive)))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        // The peer's control stream arrives during the setup.
        if self.gates.holding() {
            self.gates.streams.acquire().await?.forget();
        }
        self.inner.accept_uni().await
    }
}

#[derive(Debug)]
struct GatedControl {
    inner: BoxedReceiveStream,
    gates: Arc<Gates>,
}

impl TransportReceiveStream for GatedControl {
    fn poll_read<'a, 'b>(
        &mut self,
        cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        let mut gate = self.gates.control.lock().unwrap();
        while !gate.finished {
            let mut chunk = [0; 1024];
            let mut chunk = ReadBuf::new(&mut chunk);
            match self.inner.poll_read(cx, &mut chunk) {
                Poll::Ready(Ok(())) if chunk.filled().is_empty() => gate.finished = true,
                Poll::Ready(Ok(())) => gate.unsplit.extend_from_slice(chunk.filled()),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => break,
            }
        }
        gate.split();
        if !gate.readable.is_empty() {
            let length = gate.readable.len().min(buf.remaining());
            let readable = gate.readable.split_to(length);
            buf.put_slice(&readable);
            gate.parked = false;
            return Poll::Ready(Ok(()));
        }
        if gate.finished && gate.held.is_empty() {
            return Poll::Ready(Ok(()));
        }
        gate.parked = true;
        gate.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    fn stop(&mut self, error_code: u64) {
        self.inner.stop(error_code);
    }
}

type SubscribeCall = Pin<Box<dyn Future<Output = Result<Subscription, RequestFailure>>>>;

/// Plays the peer, the network, the session's event router and the
/// application around one client session, step by step.
struct Driver {
    client: Arc<Session>,
    server: Session,
    gates: Arc<Gates>,
    from_connection: SessionEventReceiver,
    unrouted: Option<SessionEvent>,
    call: Option<SubscribeCall>,
    subscription: Option<Subscription>,
    wrapped: Option<ClientSubscription>,
    /// The SUBSCRIBE's wire Request ID, also its logical one on the first
    /// connection.
    request_id: u64,
    handler: Option<SubscribeHandler>,
    served: Option<Subscription>,
    track_alias: Option<u64>,
    subgroups: Vec<OpenSubgroup>,
    peer: Peer,
    peer_streams: u64,
    in_flight: u64,
    control: VecDeque<Control>,
    ok_released: bool,
    done_released: bool,
    unsubscribed: bool,
    /// Updates sent and left unanswered.
    updates: Vec<tokio::task::JoinHandle<()>>,
    update_handlers: Vec<SubscribeUpdateHandler>,
    reader: Reader,
    data_receiver: Option<DataReceiver>,
    expiry_waits: Option<Wait>,
    expiry_fired: bool,
    publish_done_routed: bool,
    session_ended: bool,
    peer_received: usize,
    msg_after_end: bool,
    lost: bool,
}

impl Driver {
    async fn new() -> Self {
        let gates = Arc::new(Gates::new());
        let (client_transport, server_transport) =
            in_memory_transports(Version::Draft18, |source| source).await;
        let client_transport: BoxedConnection = Box::new(GatedTransport {
            inner: client_transport,
            gates: gates.clone(),
        });
        let ((control, control_receiver), server) = within(connect_in_memory(
            &client_transport,
            server_transport,
            Version::Draft18,
        ))
        .await;
        gates.control.lock().unwrap().holding = true;
        let (to_router, from_connection) = session_events::channel();
        let (event_sender, event_receiver) = session_events::channel();
        let context = SessionContext::new(
            Connection::new(
                client_transport,
                control,
                false,
                Lineage::first(true),
                to_router,
            ),
            event_sender,
            true,
        );
        context.subscription_steps.hold();
        let client = Arc::new(Session::new(
            control_receiver,
            context,
            event_receiver,
            None,
            None,
            Span::current(),
        ));
        let mut subscriber = client.subscriber();
        let mut call: SubscribeCall = Box::pin(async move {
            subscriber
                .subscribe(["ns"].into(), "track".into(), SubscribeOption::default())
                .await
        });
        let handler = tokio::select! {
            _ = &mut call => panic!("the SUBSCRIBE was answered before the peer read it"),
            event = next_event(&server) => match event {
                SessionEvent::Subscribe(handler) => handler,
                other => panic!("the peer got {other:?} before the SUBSCRIBE"),
            },
        };
        let mut driver = Self {
            client,
            server,
            gates,
            from_connection,
            unrouted: None,
            call: Some(call),
            subscription: None,
            wrapped: None,
            request_id: handler.request_id(),
            handler: Some(handler),
            served: None,
            track_alias: None,
            subgroups: Vec::new(),
            peer: Peer::Answering,
            peer_streams: 0,
            in_flight: 0,
            control: VecDeque::new(),
            ok_released: false,
            done_released: false,
            unsubscribed: false,
            updates: Vec::new(),
            update_handlers: Vec::new(),
            reader: Reader::Idle,
            data_receiver: None,
            expiry_waits: None,
            expiry_fired: false,
            publish_done_routed: false,
            session_ended: false,
            peer_received: 0,
            msg_after_end: false,
            lost: false,
        };
        driver.settle().await;
        driver
    }

    async fn step(&mut self, action: &str) {
        let ended = self.ended();
        let peer_received = self.peer_received;
        let channel = self.channel(self.caller()).await;
        self.act(action).await;
        self.settle().await;
        if ended && self.peer_received > peer_received {
            self.msg_after_end = true;
        }
        if matches!(channel, Channel::Unclaimed(streams) if streams > 0)
            && self.channel(self.caller()).await == Channel::Removed
            && action != "appUnsubscribes"
        {
            self.lost = true;
        }
    }

    async fn act(&mut self, action: &str) {
        match action {
            "peerOk" => {
                let handler = self.handler.take().unwrap();
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                self.served = Some(handler.into_subscription(track_alias));
                self.track_alias = Some(track_alias);
                self.control.push_back(Control::SubscribeOk);
                self.peer = Peer::Serving;
            }
            "peerSendsStream" => {
                let factory = self
                    .server
                    .publisher()
                    .create_stream(self.served.as_ref().unwrap());
                let mut subgroup = open_subgroup(&factory, self.peer_streams).await;
                send_payload(&mut subgroup, b"object").await;
                self.subgroups.push(subgroup);
                self.peer_streams += 1;
                self.in_flight += 1;
            }
            "peerDone" => {
                self.server
                    .publisher()
                    .publish_done(
                        self.served.as_ref().unwrap(),
                        PublishDoneCode::TrackEnded,
                        self.peer_streams,
                        String::new(),
                    )
                    .await
                    .unwrap();
                // A cancelled request stream takes no PUBLISH_DONE.
                if !self.unsubscribed {
                    self.control
                        .push_back(Control::PublishDone(self.peer_streams));
                }
                self.peer = Peer::Done;
            }
            "streamArrives" => {
                self.gates.streams.add_permits(1);
                self.in_flight -= 1;
            }
            "controlTask" => {
                let handed_on = self.gates.release_message();
                match (self.control.pop_front().unwrap(), handed_on) {
                    (Control::SubscribeOk, Message::SubscribeOk(_)) => self.ok_released = true,
                    (Control::PublishDone(_), Message::PublishDone(_)) => self.done_released = true,
                    (expected, handed_on) => {
                        panic!("expected {expected:?} from the peer, got {handed_on:?}")
                    }
                }
            }
            "callerGotOk" => self.run_call().await,
            "callerRegisters" => {
                self.release(|step| *step == SubscriptionStep::Register);
                self.run_call().await;
            }
            "callerReturns" => {
                self.release(|step| *step == SubscriptionStep::Return);
                self.run_call().await;
            }
            "clientWraps" => {
                let subscription = self.subscription.clone().unwrap();
                self.wrapped = Some(ClientSubscription::new(
                    self.client.clone(),
                    subscription,
                    None,
                ));
            }
            "expiryLooksUp" => {
                self.release(|step| matches!(step, SubscriptionStep::LookUp { .. }));
            }
            "expiryForgets" => {
                let SubscriptionStep::Forget {
                    stream_count,
                    counting,
                } = self.release(|step| matches!(step, SubscriptionStep::Forget { .. }))
                else {
                    unreachable!("the released step is a Forget")
                };
                self.expiry_waits = Some(Wait {
                    count: stream_count,
                    watch: counting,
                });
            }
            "expiryFires" => {
                if !self.held().contains(&SubscriptionStep::End) {
                    tokio::time::sleep(PUBLISH_DONE_GRACE_PERIOD).await;
                    let connection = self.client.context().connection();
                    let mut sinks = connection.object_sinks.lock().await;
                    sinks.restart_periods(executor::now());
                    drop(sinks);
                    self.settle().await;
                }
                self.release(|step| *step == SubscriptionStep::End);
                self.expiry_fired = true;
            }
            "eventLoopRoutes" => {
                let event = self.unrouted.take().unwrap();
                let _ = self.client.context().event_sender.send(event);
            }
            "sessionEnds" => {
                let _ = self
                    .client
                    .context()
                    .event_sender
                    .send(SessionEvent::Disconnected());
            }
            "appClaims" => {
                let mut subscriber = self.client.subscriber();
                match subscriber
                    .accept_data_receiver(self.subscription.as_ref().unwrap())
                    .await
                {
                    Ok(receiver) => {
                        self.data_receiver = Some(receiver);
                        self.reader = Reader::Reading;
                    }
                    Err(_) => self.reader = Reader::NoReceiver,
                }
            }
            "appUpdates" => {
                let subscriber = self.client.subscriber();
                let subscription = self.subscription.clone().unwrap();
                self.updates.push(tokio::spawn(async move {
                    // The peer never answers.
                    let _unanswered = subscriber.update_forward(&subscription, true).await;
                }));
            }
            "appUnsubscribes" => {
                self.client
                    .subscriber()
                    .unsubscribe(self.subscription.as_ref().unwrap())
                    .await
                    .unwrap();
                self.unsubscribed = true;
                self.control.clear();
            }
            other => panic!("unknown action {other}"),
        }
    }

    /// Polls the caller of `subscribe` until it stops at its next step or
    /// returns.
    async fn run_call(&mut self) {
        let call = self.call.as_mut().expect("the caller has not returned");
        if let Ok(subscribed) = tokio::time::timeout(SETTLED, call).await {
            self.subscription = Some(subscribed.unwrap());
            self.call = None;
        }
    }

    fn held(&self) -> Vec<SubscriptionStep> {
        self.client
            .context()
            .subscription_steps
            .held()
            .into_iter()
            .map(|(_, step)| step)
            .collect()
    }

    fn release(&self, matches: impl Fn(&SubscriptionStep) -> bool) -> SubscriptionStep {
        self.client
            .context()
            .subscription_steps
            .release_where(matches)
    }

    async fn settle(&mut self) {
        settle().await;
        while let Some(Some(event)) = self.from_connection.recv().now_or_never() {
            match event {
                SessionEvent::PublishDone(_) => {
                    let repeated = self.unrouted.replace(event);
                    assert!(repeated.is_none(), "a second PUBLISH_DONE");
                }
                other => panic!("the model has no {other:?} from the connection"),
            }
        }
        while let Some(event) = self.client.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::PublishDone(handler) => {
                    assert_eq!(handler.request_id(), self.request_id);
                    self.publish_done_routed = true;
                }
                SessionEvent::Disconnected() => self.session_ended = true,
                other => panic!("the model routes no {other:?}"),
            }
        }
        while let Some(event) = self.server.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::SubscribeUpdate(update) => {
                    self.update_handlers.push(update);
                    self.peer_received += 1;
                }
                SessionEvent::Unsubscribe(_) => self.peer_received += 1,
                other => panic!("the peer got {other:?}"),
            }
        }
    }

    fn ended(&self) -> bool {
        self.client
            .context()
            .connection()
            .subscription_ended(self.request_id)
    }

    fn caller(&self) -> Caller {
        let held = self.held();
        if self.wrapped.is_some() {
            Caller::Wrapped
        } else if self.subscription.is_some() {
            Caller::Returned
        } else if held.contains(&SubscriptionStep::Return) {
            Caller::Registered
        } else if held.contains(&SubscriptionStep::Register) {
            Caller::GotOk
        } else {
            Caller::Waiting
        }
    }

    async fn sink(&self) -> SinkState {
        let Some(track_alias) = self.track_alias else {
            return SinkState::Absent;
        };
        let connection = self.client.context().connection();
        let sinks = connection.object_sinks.lock().await;
        sinks.sink_state(track_alias)
    }

    async fn channel(&self, caller: Caller) -> Channel {
        if self.data_receiver.is_some() {
            return Channel::Claimed;
        }
        let Some(track_alias) = self.track_alias else {
            return Channel::None;
        };
        let receivers = self.client.context().receiver_map.lock().await;
        match receivers.get(&LogicalId::new(track_alias)) {
            Some(channel) if channel.receiver.is_closed() => {
                Channel::Ended(channel.receiver.queued() as u64)
            }
            Some(channel) => Channel::Unclaimed(channel.receiver.queued() as u64),
            None if caller >= Caller::Registered => Channel::Removed,
            None => Channel::None,
        }
    }

    fn expiry(&self) -> Expiry {
        if self.expiry_fired {
            return Expiry::Cancelled;
        }
        if let Some(wait) = self.expiry_waits {
            return Expiry::Waiting(wait);
        }
        self.held()
            .into_iter()
            .find_map(|step| match step {
                SubscriptionStep::LookUp { stream_count } => Some(Expiry::Queued(stream_count)),
                SubscriptionStep::Forget {
                    stream_count,
                    counting,
                } => Some(Expiry::Looked(Wait {
                    count: stream_count,
                    watch: counting,
                })),
                _ => None,
            })
            .unwrap_or(Expiry::Idle)
    }

    async fn carried_record(&self) -> bool {
        let context = self.client.context();
        let carried = context.read_carried().await.unwrap();
        carried.update(|carried| {
            carried
                .subscriptions
                .contains_key(&LogicalId::new(self.request_id))
        })
    }

    fn done(&self) -> Done {
        match &self.subscription {
            Some(subscription) => match subscription.done().now_or_never() {
                Some(Some(_)) => Done::Resolved,
                Some(None) => Done::Closed,
                None => Done::Waiting,
            },
            None if self
                .client
                .context()
                .event_sender
                .subscription_ends()
                .session_ended() =>
            {
                Done::Closed
            }
            None => Done::Waiting,
        }
    }

    async fn observed(&self) -> Observed {
        // The task ends with PUBLISH_DONE instead of reading on.
        let task_blocked = !self.done_released && !self.gates.control.lock().unwrap().parked;
        let caller = self.caller();
        let expiry = self.expiry();
        Observed {
            peer: self.peer,
            peer_streams: self.peer_streams,
            in_flight: self.in_flight,
            control: self.control.iter().copied().collect(),
            task_blocked,
            ok_in_channel: caller == Caller::Waiting && self.ok_released,
            caller,
            sink: self.sink().await,
            channel: self.channel(caller).await,
            reader: self.reader,
            expiry,
            carried_record: self.carried_record().await,
            forgotten: matches!(expiry, Expiry::Waiting(_) | Expiry::Cancelled),
            pd_event: self.unrouted.is_some(),
            pd_routed: self.publish_done_routed,
            done: self.done(),
            routes_ended: self.session_ended,
            ended: self.ended(),
            msg_after_end: self.msg_after_end,
            lost: self.lost,
        }
    }

    async fn check(&self, model: &ModelState) {
        assert_eq!(
            self.observed().await,
            model.observed,
            "the code against the model"
        );
    }
}

fn wait(value: &Value) -> Wait {
    Wait {
        count: uint(&value["count"]),
        watch: boolean(&value["watch"]),
    }
}

fn model_state(state: &Value) -> ModelState {
    let model = var(state, "s");
    let peer = match tag(&model["peer"]) {
        "PAnswering" => Peer::Answering,
        "PServing" => Peer::Serving,
        "PDone" => Peer::Done,
        other => panic!("unknown Peer {other}"),
    };
    let control = model["control"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| match tag(message) {
            "SubscribeOk" => Control::SubscribeOk,
            "PublishDone" => Control::PublishDone(uint(&message["value"])),
            other => panic!("unknown Control {other}"),
        })
        .collect();
    let caller = match tag(&model["caller"]) {
        "CWaiting" => Caller::Waiting,
        "CGotOk" => Caller::GotOk,
        "CRegistered" => Caller::Registered,
        "CReturned" => Caller::Returned,
        "CWrapped" => Caller::Wrapped,
        other => panic!("unknown Caller {other}"),
    };
    let sink = &model["sink"];
    let sink = match tag(sink) {
        "SAbsent" => SinkState::Absent,
        "SBuffer" => SinkState::Buffer(uint(&sink["value"])),
        "SReceiver" => SinkState::Receiver(uint(&sink["value"])),
        "SCancelled" => SinkState::Cancelled,
        other => panic!("unknown Sink {other}"),
    };
    let channel = &model["channel"];
    let channel = match tag(channel) {
        "NoChannel" => Channel::None,
        "Unclaimed" => Channel::Unclaimed(uint(&channel["value"])),
        "Claimed" => Channel::Claimed,
        "Removed" => Channel::Removed,
        "Ended" => Channel::Ended(uint(&channel["value"])),
        other => panic!("unknown Channel {other}"),
    };
    let reader = match tag(&model["reader"]) {
        "RIdle" => Reader::Idle,
        "RReading" => Reader::Reading,
        "RNoReceiver" => Reader::NoReceiver,
        other => panic!("unknown Reader {other}"),
    };
    let expiry = &model["expiry"];
    let expiry = match tag(expiry) {
        "EIdle" => Expiry::Idle,
        "EQueued" => Expiry::Queued(uint(&expiry["value"])),
        "ELooked" => Expiry::Looked(wait(&expiry["value"])),
        "EWaiting" => Expiry::Waiting(wait(&expiry["value"])),
        "ECancelled" => Expiry::Cancelled,
        other => panic!("unknown Expiry {other}"),
    };
    let done = match tag(&model["done"]) {
        "DWaiting" => Done::Waiting,
        "DResolved" => Done::Resolved,
        "DClosed" => Done::Closed,
        other => panic!("unknown Done {other}"),
    };
    ModelState {
        action: action(state).to_string(),
        observed: Observed {
            peer,
            peer_streams: uint(&model["peerStreams"]),
            in_flight: uint(&model["inFlight"]),
            control,
            task_blocked: boolean(&model["taskBlocked"]),
            ok_in_channel: boolean(&model["okInChannel"]),
            caller,
            sink,
            channel,
            reader,
            expiry,
            carried_record: boolean(&model["carriedRecord"]),
            forgotten: boolean(&model["forgotten"]),
            pd_event: boolean(&model["pdEvent"]),
            pd_routed: boolean(&model["pdRouted"]),
            done,
            routes_ended: boolean(&model["routesEnded"]),
            ended: boolean(&model["ended"]),
            msg_after_end: boolean(&model["msgAfterEnd"]),
            lost: boolean(&model["lost"]),
        },
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    driver.check(&states[0]).await;
    for (index, state) in states.iter().enumerate().skip(1) {
        eprintln!(
            "{} step {index}: {} {:?}",
            trace.path.display(),
            state.action,
            state.observed
        );
        driver.step(&state.action).await;
        driver.check(state).await;
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
