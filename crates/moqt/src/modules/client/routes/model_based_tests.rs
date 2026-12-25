use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures::FutureExt;
use serde_json::Value;
use tokio::{sync::oneshot, task::AbortHandle};
use tracing::Span;

use super::*;
use crate::{
    RequestErrorCode, RequestFailure, Session, SessionEvent, TerminationErrorCode, TrackName,
    TrackNamespace,
    client::Session as ClientSession,
    modules::{
        client::{
            event_handler::{EventHandler, HandlerId},
            track_writer::TrackWriter,
        },
        moqt::{
            control_plane::{
                control_messages::messages::publish_namespace_done::PublishNamespaceDone,
                handler::{
                    publish_namespace_cancel_handler::PublishNamespaceCancelHandler,
                    publish_namespace_done_handler::PublishNamespaceDoneHandler,
                },
            },
            domains::{
                connection::Lineage,
                namespace_watchers::NamespaceEventReceiver,
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver, SessionEventSender},
            },
            version::Version,
        },
        test_support::{in_memory_connection, quint_replay, route_steps::RouteStep},
    },
    namespace::NamespaceInterest,
    publish::{OriginalPublisher, PublishOption, Retention},
    subscribe::SubscribeOption,
};

const HANDLER_SENTINEL: u64 = u64::MAX;

fn track_namespace() -> TrackNamespace {
    TrackNamespace::from(["ns"])
}

fn track_name() -> TrackName {
    TrackName::from("track")
}

fn retention() -> Retention {
    Retention::For(Duration::from_secs(60))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Subscribe,
    Publish,
    SubscribeNamespace,
    NamespaceAnnounce(bool),
    Other,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    AckSubscribeNamespace,
    RejectTrackDoesNotExist,
    RejectUninterested,
    Unexpected(String),
    NoResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    ConsumedBy(String),
    ServedSubscribe { writer: bool },
    WatchNotified(bool),
    Answered(Answer),
    Ignored,
    Broke,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Consumed {
    NotConsumed,
    ConsumedAt(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Done {
    event: Event,
    snapshot: Vec<String>,
    called: Vec<String>,
    consumed_at: Consumed,
    outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Last {
    NoEvent,
    Done(Done),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextResult {
    NoNextCall,
    NextTrue,
    NextFalse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    Waiting,
    AtHandlers,
    AtOrigin,
    AtWatchers,
    AtAnswer,
    Finished,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    handlers: Vec<String>,
    origin_tracks: bool,
    writer: bool,
    subscriber_closed: bool,
    wake_pending: bool,
    watchers_open: bool,
    ended_signal: bool,
    session_ended: bool,
    session_dropped: bool,
    stage: Stage,
    current: Event,
    snapshot: Vec<String>,
    remaining: Vec<String>,
    called: Vec<String>,
    consumed_at: Consumed,
    last: Last,
    next_result: NextResult,
}

struct ModelState {
    action: String,
    h: Option<String>,
    consume: Option<bool>,
    serves: Option<bool>,
    observed: Observed,
}

#[derive(Clone, Copy)]
enum HandlerResponse {
    Pass,
    Consume,
    Serve,
}

struct TestHandler {
    response: Mutex<Option<HandlerResponse>>,
    origin: OriginalPublisher,
}

impl TestHandler {
    fn new(origin: OriginalPublisher) -> Self {
        Self {
            response: Mutex::new(None),
            origin,
        }
    }

    fn respond(&self, response: HandlerResponse) {
        *self.response.lock().unwrap() = Some(response);
    }
}

#[async_trait]
impl EventHandler for TestHandler {
    async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        let response = self
            .response
            .lock()
            .unwrap()
            .take()
            .expect("the test sets the response before the handler is called");
        match response {
            HandlerResponse::Pass => Some(event),
            HandlerResponse::Consume => None,
            HandlerResponse::Serve => {
                if let SessionEvent::Subscribe(handler) = event {
                    let _ = self.origin.accept_subscribe(handler).await;
                }
                None
            }
        }
    }
}

struct Dispatch {
    event: Event,
    snapshot: Vec<String>,
    called: Vec<String>,
    consumed_at: Option<String>,
}

/// A client session over an in-memory connection, and the server session at
/// its other end.
async fn connected_pair(
    (event_sender, event_receiver): (SessionEventSender, SessionEventReceiver),
) -> (Session, Session) {
    let (connection, control_receiver, peer) = in_memory_connection(
        Version::Draft18,
        |source| source,
        Lineage::first(false),
        event_sender.clone(),
    )
    .await;
    let session = Session::new(
        control_receiver,
        SessionContext::new(connection, event_sender, false),
        event_receiver,
        None,
        None,
        Span::current(),
    );
    (session, peer)
}

struct Driver {
    routes: Arc<Routes>,
    client: Option<ClientSession>,
    peer: Arc<Session>,
    event_sender: SessionEventSender,
    writer: Option<TrackWriter>,
    namespace_watches: Vec<NamespaceEventReceiver>,
    handlers: BTreeMap<u64, Arc<TestHandler>>,
    handler_names: BTreeMap<u64, String>,
    name_to_id: BTreeMap<String, u64>,
    tasks: Vec<AbortHandle>,
    dispatch: Option<Dispatch>,
    answer: Option<oneshot::Receiver<Answer>>,
    last: Last,
    next_result: NextResult,
    session_ended: bool,
    session_dropped: bool,
    announce_seq: u64,
    publish_seq: u64,
    subscriber_sessions: Vec<Session>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Driver {
    async fn new() -> Self {
        let (event_sender, event_receiver) = session_events::channel();
        let (moqt, peer) = connected_pair((event_sender.clone(), event_receiver)).await;
        let client = ClientSession::new(moqt);
        let routes = client.routes().clone();
        routes.route_steps.hold();
        let mut handlers = BTreeMap::new();
        let mut handler_names = BTreeMap::new();
        let mut name_to_id = BTreeMap::new();
        let handler = Arc::new(TestHandler::new(routes.origin.clone()));
        let id = routes.add_handler(handler.clone()).0;
        handlers.insert(id, handler);
        handler_names.insert(id, "h1".to_string());
        name_to_id.insert("h1".to_string(), id);
        let writer = TrackWriter::new(routes.clone(), track_namespace(), track_name(), None);
        let watch = routes.watchers.watch(TrackNamespace::from(["announced"]));
        routes
            .origin
            .ensure_track(&track_namespace(), &track_name(), 0, retention())
            .await
            .unwrap();
        let mut driver = Self {
            routes,
            client: Some(client),
            peer: Arc::new(peer),
            event_sender,
            writer: Some(writer),
            namespace_watches: vec![watch],
            handlers,
            handler_names,
            name_to_id,
            tasks: Vec::new(),
            dispatch: None,
            answer: None,
            last: Last::NoEvent,
            next_result: NextResult::NoNextCall,
            session_ended: false,
            session_dropped: false,
            announce_seq: 0,
            publish_seq: 0,
            subscriber_sessions: Vec::new(),
        };
        driver.wait_route(|step| step == RouteStep::Waiting).await;
        driver
    }

    fn route_held(&self) -> Option<RouteStep> {
        self.routes
            .route_steps
            .held_live()
            .into_iter()
            .next()
            .map(|(_, step)| step)
    }

    async fn wait_route(&mut self, matches: impl Fn(RouteStep) -> bool) {
        for _ in 0..100_000 {
            if let Some(step) = self.route_held()
                && matches(step)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the route task did not reach its next step");
    }

    async fn wait_route_gone(&mut self) {
        for _ in 0..100_000 {
            if self.route_held().is_none()
                && (self.routes.route_finished() || !self.routes.ended().borrow().to_owned())
            {
                return;
            }
            if self.route_held().is_none() {
                // The task was aborted, so its next hook will never be reached.
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                if self.route_held().is_none() {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }
        panic!("the route task did not stop");
    }

    fn handler_name(&self, id: u64) -> String {
        self.handler_names
            .get(&id)
            .cloned()
            .expect("the handler was registered by this test")
    }

    fn next_namespace(&mut self) -> TrackNamespace {
        self.announce_seq += 1;
        TrackNamespace::from(["announced".to_string(), format!("n{}", self.announce_seq)])
    }

    async fn inject(&mut self, event: &Event) {
        self.answer = None;
        match event {
            // A connection of its own: a second SUBSCRIBE of one track on one
            // connection is refused as a duplicate (draft-18 §5.1) before it
            // reaches the route.
            Event::Subscribe => {
                let (session, peer) = connected_pair(session_events::channel()).await;
                let (sender, receiver) = oneshot::channel();
                self.answer = Some(receiver);
                let handle = tokio::spawn(async move {
                    let mut subscriber = peer.subscriber();
                    let result = subscriber
                        .subscribe(track_namespace(), track_name(), SubscribeOption::default())
                        .await;
                    let answer = match result {
                        Ok(_) => Answer::Unexpected("SUBSCRIBE_OK".to_string()),
                        Err(failure) => answer_from_failure(failure),
                    };
                    let _ = sender.send(answer);
                });
                self.tasks.push(handle.abort_handle());
                self.event_sender
                    .send(session.receive_event().await.unwrap())
                    .unwrap();
                self.subscriber_sessions.push(session);
            }
            Event::Publish => {
                let peer = self.peer.clone();
                let (sender, receiver) = oneshot::channel();
                self.answer = Some(receiver);
                // A track of its own, as a PUBLISH of a track still pending is
                // refused as a duplicate before it reaches the route.
                self.publish_seq += 1;
                let published = TrackName::from(format!("published{}", self.publish_seq).as_str());
                let handle = tokio::spawn(async move {
                    let result = peer
                        .publisher()
                        .publish(track_namespace(), published, PublishOption::default())
                        .await;
                    let answer = match result {
                        Ok(_) => Answer::Unexpected("PUBLISH_OK".to_string()),
                        Err(failure) => answer_from_failure(failure),
                    };
                    let _ = sender.send(answer);
                });
                self.tasks.push(handle.abort_handle());
            }
            Event::SubscribeNamespace => {
                let peer = self.peer.clone();
                let (sender, receiver) = oneshot::channel();
                self.answer = Some(receiver);
                let handle = tokio::spawn(async move {
                    let result = peer
                        .subscriber()
                        .subscribe_namespace(
                            TrackNamespace::from(["announced"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await;
                    let answer = match result {
                        Ok(()) => Answer::AckSubscribeNamespace,
                        Err(failure) => answer_from_failure(failure),
                    };
                    let _ = sender.send(answer);
                });
                self.tasks.push(handle.abort_handle());
            }
            Event::NamespaceAnnounce(true) => {
                let namespace = self.next_namespace();
                let peer = self.peer.clone();
                let handle = tokio::spawn(async move {
                    let _ = peer.publisher().publish_namespace(namespace).await;
                });
                self.tasks.push(handle.abort_handle());
            }
            // A peer says nothing about a namespace it never announced, so the
            // events that name one are handed to the route directly.
            Event::NamespaceAnnounce(false) => {
                let done = PublishNamespaceDone::new(self.next_namespace());
                self.event_sender
                    .send(SessionEvent::PublishNamespaceDone(
                        PublishNamespaceDoneHandler::new(done, 0),
                    ))
                    .unwrap();
            }
            Event::Other => {
                let cancel = PublishNamespaceCancelHandler::new(
                    self.next_namespace(),
                    RequestErrorCode::InternalError,
                    String::new(),
                );
                self.event_sender
                    .send(SessionEvent::PublishNamespaceCancel(cancel))
                    .unwrap();
            }
            Event::Disconnected => {
                self.event_sender
                    .send(SessionEvent::Disconnected())
                    .unwrap();
            }
        }
    }

    async fn receive(&mut self, event: Event) {
        self.inject(&event).await;
        self.routes
            .route_steps
            .release_live_step(RouteStep::Waiting);
        for _ in 0..100_000 {
            tokio::task::yield_now().await;
            if let Some(step) = self.route_held()
                && matches!(step, RouteStep::Snapshot { .. } | RouteStep::BeforeOrigin)
            {
                break;
            }
        }
        let step = self.route_held().expect("the route task stopped");
        let snapshot = match step {
            RouteStep::Snapshot { first, second } => {
                let mut snapshot = Vec::new();
                for id in [first, second] {
                    if id != HANDLER_SENTINEL {
                        snapshot.push(self.handler_name(id));
                    }
                }
                snapshot
            }
            RouteStep::BeforeOrigin => Vec::new(),
            other => panic!("the route stopped at {other:?} after receiving"),
        };
        if event == Event::Disconnected {
            self.session_ended = true;
        }
        self.dispatch = Some(Dispatch {
            event,
            snapshot,
            called: Vec::new(),
            consumed_at: None,
        });
    }

    fn finish(&mut self, outcome: Outcome) {
        let dispatch = self.dispatch.take().expect("an event is in flight");
        let consumed_at = match dispatch.consumed_at {
            Some(name) => Consumed::ConsumedAt(name),
            None => Consumed::NotConsumed,
        };
        self.last = Last::Done(Done {
            event: dispatch.event,
            snapshot: dispatch.snapshot,
            called: dispatch.called,
            consumed_at,
            outcome,
        });
    }

    async fn call_handler(&mut self, consume: bool, serves: bool) {
        if let Some(RouteStep::Snapshot { first, second }) = self.route_held() {
            self.routes
                .route_steps
                .release_live_step(RouteStep::Snapshot { first, second });
            for _ in 0..100_000 {
                tokio::task::yield_now().await;
                if matches!(self.route_held(), Some(RouteStep::Handler { .. })) {
                    break;
                }
            }
        }
        let RouteStep::Handler { id } =
            self.route_held().expect("the route stops before a handler")
        else {
            panic!("the route is not before a handler");
        };
        let name = self.handler_name(id);
        let event = self
            .dispatch
            .as_ref()
            .expect("an event is in flight")
            .event
            .clone();
        let response = if !consume {
            HandlerResponse::Pass
        } else if serves && event == Event::Subscribe {
            HandlerResponse::Serve
        } else {
            HandlerResponse::Consume
        };
        self.handlers
            .get(&id)
            .expect("a known handler")
            .respond(response);
        let dispatch = self.dispatch.as_mut().expect("an event is in flight");
        dispatch.called.push(name.clone());
        if consume {
            dispatch.consumed_at = Some(name.clone());
        }
        self.routes
            .route_steps
            .release_live_step(RouteStep::Handler { id });
        if consume {
            self.wait_route(|step| step == RouteStep::Waiting).await;
            self.finish(Outcome::ConsumedBy(name));
        } else {
            for _ in 0..100_000 {
                tokio::task::yield_now().await;
                if let Some(step) = self.route_held()
                    && matches!(step, RouteStep::Handler { .. } | RouteStep::BeforeOrigin)
                {
                    return;
                }
            }
            panic!("the route did not continue after the handler");
        }
    }

    async fn origin_step(&mut self) {
        self.routes
            .route_steps
            .release_live_step(RouteStep::BeforeOrigin);
        for _ in 0..100_000 {
            tokio::task::yield_now().await;
            if let Some(step) = self.route_held()
                && matches!(step, RouteStep::Waiting | RouteStep::BeforeWatchers)
            {
                break;
            }
        }
        match self.route_held().expect("the route continued after origin") {
            RouteStep::Waiting => {
                let writer = self.writer.is_some();
                self.finish(Outcome::ServedSubscribe { writer });
            }
            RouteStep::BeforeWatchers => {}
            other => panic!("the route stopped at {other:?} after origin"),
        }
    }

    async fn watchers_step(&mut self) {
        self.routes
            .route_steps
            .release_live_step(RouteStep::BeforeWatchers);
        for _ in 0..100_000 {
            tokio::task::yield_now().await;
            if let Some(step) = self.route_held()
                && matches!(step, RouteStep::Waiting | RouteStep::BeforeAnswer)
            {
                break;
            }
        }
        let event = self
            .dispatch
            .as_ref()
            .expect("an event is in flight")
            .event
            .clone();
        match self
            .route_held()
            .expect("the route continued after watchers")
        {
            RouteStep::Waiting => {
                let Event::NamespaceAnnounce(_) = event else {
                    panic!("watchers consumed a non-announcement event");
                };
                let received = self.namespace_watches[0]
                    .recv()
                    .now_or_never()
                    .expect("the announced namespace reaches the watcher")
                    .expect("the namespace watcher is open");
                self.finish(Outcome::WatchNotified(received.active));
            }
            RouteStep::BeforeAnswer if matches!(event, Event::NamespaceAnnounce(_)) => {
                panic!("watchers passed a namespace announcement")
            }
            RouteStep::BeforeAnswer => {}
            other => panic!("the route stopped at {other:?} after watchers"),
        }
    }

    async fn answer_step(&mut self) {
        let event = self
            .dispatch
            .as_ref()
            .expect("an event is in flight")
            .event
            .clone();
        self.routes
            .route_steps
            .release_live_step(RouteStep::BeforeAnswer);
        if event == Event::Disconnected {
            for _ in 0..100_000 {
                tokio::task::yield_now().await;
                if self.routes.route_finished() && self.route_held().is_none() {
                    break;
                }
            }
            assert!(
                self.routes.route_finished(),
                "the route finished on Disconnected"
            );
            self.finish(Outcome::Broke);
            return;
        }
        self.wait_route(|step| step == RouteStep::Waiting).await;
        let outcome = match event {
            Event::SubscribeNamespace | Event::Subscribe | Event::Publish => {
                Outcome::Answered(self.answer().await)
            }
            Event::Other => Outcome::Ignored,
            Event::NamespaceAnnounce(_) | Event::Disconnected => {
                panic!("unexpected event at answer: {event:?}")
            }
        };
        self.finish(outcome);
    }

    async fn answer(&mut self) -> Answer {
        let Some(mut receiver) = self.answer.take() else {
            return Answer::NoResponse;
        };
        for _ in 0..100_000 {
            match receiver.try_recv() {
                Ok(answer) => return answer,
                Err(oneshot::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(oneshot::error::TryRecvError::Closed) => return Answer::NoResponse,
            }
        }
        Answer::NoResponse
    }

    async fn abort_task(&mut self) {
        self.client
            .as_ref()
            .expect("the session has not been dropped")
            .stop_event_loop();
        self.wait_route_gone().await;
        self.dispatch = None;
    }

    async fn close_session(&mut self) {
        self.client
            .as_ref()
            .expect("the session has not been dropped")
            .close_with_error(TerminationErrorCode::NoError, "");
        self.wait_route_gone().await;
        self.dispatch = None;
        self.session_ended = true;
    }

    async fn drop_session(&mut self) {
        drop(self.client.take().expect("the session is dropped once"));
        self.session_dropped = true;
        self.session_ended = true;
        self.wait_route_gone().await;
        self.dispatch = None;
    }

    async fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "receive" => {
                let event = after.observed.current.clone();
                self.receive(event).await;
            }
            "callHandler" => {
                self.call_handler(
                    after.consume.expect("callHandler picks consume"),
                    after.serves.unwrap_or(false),
                )
                .await;
            }
            "originStep" => self.origin_step().await,
            "watchersStep" => self.watchers_step().await,
            "answerStep" => self.answer_step().await,
            "abortTask" => self.abort_task().await,
            "closeSession" => self.close_session().await,
            "dropSession" => self.drop_session().await,
            "watchNamespaces" => {
                let watch = self
                    .routes
                    .watchers
                    .watch(TrackNamespace::from(["announced"]));
                self.namespace_watches.push(watch);
            }
            "watchTrack" => {
                self.writer = Some(TrackWriter::new(
                    self.routes.clone(),
                    track_namespace(),
                    track_name(),
                    None,
                ));
            }
            "dropWriter" => drop(self.writer.take()),
            "nextSubscriber" => {
                let result = self
                    .writer
                    .as_ref()
                    .expect("a TrackWriter is watched")
                    .next_subscriber()
                    .now_or_never()
                    .expect("next_subscriber is ready when closed or a wake waits");
                self.next_result = if result {
                    NextResult::NextTrue
                } else {
                    NextResult::NextFalse
                };
            }
            "registerTrack" => {
                self.routes
                    .origin
                    .ensure_track(&track_namespace(), &track_name(), 0, retention())
                    .await
                    .unwrap();
            }
            "endTrack" => {
                self.routes
                    .origin
                    .end_track(&track_namespace(), &track_name())
                    .await
                    .unwrap();
            }
            "addHandler" => {
                let name = after.h.clone().expect("addHandler picks h");
                let handler = Arc::new(TestHandler::new(self.routes.origin.clone()));
                let id = self.routes.add_handler(handler.clone()).0;
                self.handlers.insert(id, handler);
                self.handler_names.insert(id, name.clone());
                self.name_to_id.insert(name, id);
            }
            "removeHandler" => {
                let name = after.h.clone().expect("removeHandler picks h");
                let id = self
                    .name_to_id
                    .remove(&name)
                    .expect("the handler is registered");
                self.routes.remove_handler(HandlerId(id));
            }
            "init" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn observed_stage(&self) -> Stage {
        if self.routes.route_finished() {
            return Stage::Finished;
        }
        match self.route_held() {
            Some(RouteStep::Waiting) => Stage::Waiting,
            Some(RouteStep::Snapshot { .. } | RouteStep::Handler { .. }) => Stage::AtHandlers,
            Some(RouteStep::BeforeOrigin) => Stage::AtOrigin,
            Some(RouteStep::BeforeWatchers) => Stage::AtWatchers,
            Some(RouteStep::BeforeAnswer) => Stage::AtAnswer,
            None => Stage::Aborted,
        }
    }

    async fn observed(&self) -> Observed {
        let handlers = self
            .routes
            .handler_ids()
            .into_iter()
            .map(|id| {
                self.handler_names
                    .get(&id)
                    .cloned()
                    .expect("the handler was added by this test")
            })
            .collect();
        let writer = self.writer.is_some();
        let (subscriber_closed, wake) = self
            .writer
            .as_ref()
            .map_or((false, false), |writer| writer.watcher_state());
        let wake_pending = wake && !subscriber_closed;
        let ended = *self.routes.ended().borrow();
        let (current, snapshot, remaining, called, consumed_at) = match &self.dispatch {
            Some(dispatch) => {
                let remaining = dispatch.snapshot[dispatch.called.len()..].to_vec();
                let consumed_at = match &dispatch.consumed_at {
                    Some(name) => Consumed::ConsumedAt(name.clone()),
                    None => Consumed::NotConsumed,
                };
                (
                    dispatch.event.clone(),
                    dispatch.snapshot.clone(),
                    remaining,
                    dispatch.called.clone(),
                    consumed_at,
                )
            }
            None => (
                Event::Other,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Consumed::NotConsumed,
            ),
        };
        Observed {
            handlers,
            origin_tracks: self
                .routes
                .origin
                .has_live_track(&track_namespace(), &track_name())
                .await,
            writer,
            subscriber_closed,
            wake_pending,
            watchers_open: !self.routes.watchers.probes().is_empty(),
            ended_signal: ended,
            session_ended: self.session_ended,
            session_dropped: self.session_dropped,
            stage: self.observed_stage(),
            current,
            snapshot,
            remaining,
            called,
            consumed_at,
            last: self.last.clone(),
            next_result: self.next_result,
        }
    }
}

fn answer_from_failure(failure: RequestFailure) -> Answer {
    match failure {
        RequestFailure::Rejected {
            code: RequestErrorCode::TrackDoesNotExist,
            ..
        } => Answer::RejectTrackDoesNotExist,
        RequestFailure::Rejected {
            code: RequestErrorCode::Uninterested,
            ..
        } => Answer::RejectUninterested,
        RequestFailure::Rejected { code, .. } => Answer::Unexpected(format!("{code:?}")),
        other => Answer::Unexpected(other.to_string()),
    }
}

fn parse_event(value: &Value) -> Event {
    match value["tag"].as_str().unwrap() {
        "Subscribe" => Event::Subscribe,
        "Publish" => Event::Publish,
        "SubscribeNamespace" => Event::SubscribeNamespace,
        "NamespaceAnnounce" => Event::NamespaceAnnounce(value["value"].as_bool().unwrap()),
        "Other" => Event::Other,
        "Disconnected" => Event::Disconnected,
        other => panic!("unknown Event {other}"),
    }
}

fn parse_strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect()
}

fn parse_consumed(value: &Value) -> Consumed {
    match value["tag"].as_str().unwrap() {
        "NotConsumed" => Consumed::NotConsumed,
        "ConsumedAt" => Consumed::ConsumedAt(value["value"].as_str().unwrap().to_string()),
        other => panic!("unknown Consumed {other}"),
    }
}

fn parse_answer(value: &Value) -> Answer {
    match value["tag"].as_str().unwrap() {
        "AckSubscribeNamespace" => Answer::AckSubscribeNamespace,
        "RejectTrackDoesNotExist" => Answer::RejectTrackDoesNotExist,
        "RejectUninterested" => Answer::RejectUninterested,
        other => panic!("unknown Answer {other}"),
    }
}

fn parse_outcome(value: &Value) -> Outcome {
    match value["tag"].as_str().unwrap() {
        "ConsumedBy" => Outcome::ConsumedBy(value["value"].as_str().unwrap().to_string()),
        "ServedSubscribe" => Outcome::ServedSubscribe {
            writer: value["value"]["writer"].as_bool().unwrap(),
        },
        "WatchNotified" => Outcome::WatchNotified(value["value"].as_bool().unwrap()),
        "Answered" => Outcome::Answered(parse_answer(&value["value"])),
        "Ignored" => Outcome::Ignored,
        "Broke" => Outcome::Broke,
        other => panic!("unknown Outcome {other}"),
    }
}

fn parse_last(value: &Value) -> Last {
    match value["tag"].as_str().unwrap() {
        "NoEvent" => Last::NoEvent,
        "Done" => Last::Done(Done {
            event: parse_event(&value["value"]["event"]),
            snapshot: parse_strings(&value["value"]["snapshot"]),
            called: parse_strings(&value["value"]["called"]),
            consumed_at: parse_consumed(&value["value"]["consumedAt"]),
            outcome: parse_outcome(&value["value"]["outcome"]),
        }),
        other => panic!("unknown Last {other}"),
    }
}

fn parse_stage(value: &Value) -> Stage {
    match value["tag"].as_str().unwrap() {
        "Waiting" => Stage::Waiting,
        "AtHandlers" => Stage::AtHandlers,
        "AtOrigin" => Stage::AtOrigin,
        "AtWatchers" => Stage::AtWatchers,
        "AtAnswer" => Stage::AtAnswer,
        "Finished" => Stage::Finished,
        "Aborted" => Stage::Aborted,
        other => panic!("unknown Stage {other}"),
    }
}

fn parse_next(value: &Value) -> NextResult {
    match value["tag"].as_str().unwrap() {
        "NoNextCall" => NextResult::NoNextCall,
        "NextTrue" => NextResult::NextTrue,
        "NextFalse" => NextResult::NextFalse,
        other => panic!("unknown NextResult {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    let s = quint_replay::var(state, "s");
    ModelState {
        action: quint_replay::action(state).to_string(),
        h: quint_replay::nondet(state, "h").map(|value| value.as_str().unwrap().to_string()),
        consume: quint_replay::nondet(state, "consume").and_then(|value| value.as_bool()),
        serves: quint_replay::nondet(state, "serves").and_then(|value| value.as_bool()),
        observed: Observed {
            handlers: parse_strings(&s["handlers"]),
            origin_tracks: s["originTracks"].as_bool().unwrap(),
            writer: s["writer"].as_bool().unwrap(),
            subscriber_closed: s["subscriberClosed"].as_bool().unwrap(),
            wake_pending: s["wakePending"].as_bool().unwrap(),
            watchers_open: s["watchersOpen"].as_bool().unwrap(),
            ended_signal: s["endedSignal"].as_bool().unwrap(),
            session_ended: s["sessionEnded"].as_bool().unwrap(),
            session_dropped: s["sessionDropped"].as_bool().unwrap(),
            stage: parse_stage(&s["stage"]),
            current: parse_event(&s["current"]),
            snapshot: parse_strings(&s["snapshot"]),
            remaining: parse_strings(&s["remaining"]),
            called: parse_strings(&s["called"]),
            consumed_at: parse_consumed(&s["consumedAt"]),
            last: parse_last(&s["last"]),
            next_result: parse_next(&s["nextResult"]),
        },
    }
}

async fn replay(trace: &quint_replay::Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    assert_eq!(
        driver.observed().await,
        states[0].observed,
        "the initial state"
    );
    for (index, pair) in states.windows(2).enumerate() {
        let after = &pair[1];
        eprintln!(
            "{} step {}: {} h={:?} consume={:?}",
            trace.path.display(),
            index + 1,
            after.action,
            after.h,
            after.consume
        );
        driver.step(after).await;
        let observed = driver.observed().await;
        assert_eq!(
            observed,
            after.observed,
            "step {} ({})",
            index + 1,
            after.action
        );
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = quint_replay::traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
