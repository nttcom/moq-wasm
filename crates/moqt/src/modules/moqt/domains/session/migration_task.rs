use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use anyhow::Context;
use futures::{
    FutureExt,
    future::{join_all, select_all},
};
use tokio::sync::watch;
use tracing::Span;

use crate::modules::extensions::mutex::lock_ignoring_poison;
#[cfg(test)]
use crate::modules::test_support::namespace_steps::NamespaceStep;
#[cfg(test)]
use crate::modules::test_support::update_steps::{UpdateCarried, UpdateStep};
use crate::{
    RequestFailure, SessionEvent, TerminationErrorCode, TrackNamespace,
    modules::{
        executor::{self, BoxFuture, JoinHandle},
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::content_exists::ContentExists, unsubscribe::Unsubscribe,
                },
                enums::RequestId,
                handler::{
                    fetch_cancel_handler::FetchCancelHandler,
                    publish_done_handler::PublishDoneHandler,
                },
            },
            data_plane::stream::open_subgroups::OpenSubgroups,
            domains::{
                connection::{
                    Connection, CutoverStart, Lineage, LogicalId, ServedRequest, SinkCutover,
                    SinkReceiver,
                },
                group_cutover::GroupCutover,
                publisher::{send_publish, send_publish_namespace},
                session_context::{
                    CarriedSubscription, PublishDoneInfo, PublishSubscriptionTarget, SessionContext,
                },
                session_creator::{ClientEndpoint, refuses_token},
                session_events::{self, MAX_UNREAD_EVENTS, SessionEventReceiver},
                subscriber::{
                    namespace::send_subscribe_namespace, subscribe::send_carried_subscribe,
                },
            },
            runtime::tasks::connection_tasks::ConnectionTasks,
            version::{
                ControlReceiver, Notification, OutgoingRequest, Version,
                track_subscriptions::SubscriptionRequest,
            },
        },
        transport::transport_connection::TransportClose,
    },
    namespace::NamespaceInterest,
    object::Location,
    publish::PublishDoneCode,
    subscribe::UnsubscribeHandler,
    subscribe::{FilterType, SubscribeOption},
};

#[cfg(not(test))]
const MIGRATION_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const MIGRATION_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(500);
#[cfg(not(test))]
const RECONNECT_LIMIT: Duration = Duration::from_secs(60);
#[cfg(test)]
const RECONNECT_LIMIT: Duration = Duration::from_secs(2);
const RECONNECT_FIRST_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(10);
const CUTOVER_LIMIT: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const PREVIOUS_CONNECTION_GRACE: Duration = Duration::from_secs(5);
#[cfg(test)]
const PREVIOUS_CONNECTION_GRACE: Duration = Duration::from_millis(1200);
// No message tells that the peer will open no further stream, so only time
// tells a gap between two groups from an idle track.
#[cfg(not(test))]
const PREVIOUS_CONNECTION_QUIET: Duration = Duration::from_secs(1);
#[cfg(test)]
const PREVIOUS_CONNECTION_QUIET: Duration = Duration::from_millis(200);
/// Attempting to hold more events than this back in the deferred queue fails
/// the attempt, so a peer flooding deferred events cannot grow it without
/// bound while the migration waits for its answers.
const MAX_DEFERRED_EVENTS: usize = 2 * MAX_UNREAD_EVENTS;

pub(crate) struct Follow {
    pub(crate) reconnect: Arc<dyn ClientEndpoint>,
    pub(crate) url: String,
    pub(crate) connection_events: SessionEventReceiver,
}

pub(crate) struct MigrationTask {
    session: Arc<SessionContext>,
    join_handle: JoinHandle,
}

impl MigrationTask {
    pub(crate) fn run(
        session: Arc<SessionContext>,
        first_tasks: ConnectionTasks,
        follow: Follow,
        closed_sender: watch::Sender<Option<TransportClose>>,
        session_span: Span,
    ) -> Self {
        let current = Live {
            connection: session.connection(),
            events: Events::new(follow.connection_events),
            _tasks: first_tasks,
        };
        let router = Router {
            session: session.clone(),
            reconnect: follow.reconnect,
            url: follow.url,
            closed_sender,
            session_span,
        };
        Self {
            session,
            join_handle: executor::spawn("Session Migration", router.route(current)),
        }
    }
}

impl Drop for MigrationTask {
    fn drop(&mut self) {
        self.join_handle.abort();
        self.session.end_moves();
    }
}

struct Live {
    connection: Arc<Connection>,
    events: Events,
    _tasks: ConnectionTasks,
}

struct Events {
    receiver: SessionEventReceiver,
    deferred: VecDeque<SessionEvent>,
}

impl Events {
    fn new(receiver: SessionEventReceiver) -> Self {
        Self {
            receiver,
            deferred: VecDeque::new(),
        }
    }

    fn defer(&mut self, event: SessionEvent) {
        self.receiver.defer();
        self.deferred.push_back(event);
    }

    async fn recv(&mut self) -> Option<SessionEvent> {
        match self.deferred.pop_front() {
            Some(event) => {
                self.receiver.deferred_read();
                Some(event)
            }
            None => self.receiver.recv().await,
        }
    }
}

/// An attempt's connection, closed and reported unless the move commits.
struct Attempt {
    session: Arc<SessionContext>,
    connection: Arc<Connection>,
    committed: bool,
}

impl Attempt {
    fn new(session: Arc<SessionContext>, connection: Arc<Connection>) -> Self {
        session.set_migrating(connection.clone());
        Self {
            session,
            connection,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.session.clear_migrating(&self.connection);
        self.connection.end_pending_fetches();
        self.connection.close(TerminationErrorCode::NoError, "");
        report_ended_requests(&self.session, &self.connection);
    }
}

struct Previous {
    live: Live,
    released: BoxFuture<()>,
    staying: Vec<LogicalId>,
    /// Namespace subscriptions not sent again on the next connection.
    dropped: Vec<LogicalId>,
}

struct Migrated {
    live: Live,
    released: BoxFuture<()>,
    staying: Vec<LogicalId>,
    dropped: Vec<LogicalId>,
}

struct Move {
    migrated: BoxFuture<anyhow::Result<Migrated>>,
    deadline: watch::Sender<Option<Duration>>,
    /// PUBLISHes the connection being left unsubscribed from, by their
    /// Request ID there. Handled once the move ends: by then a new
    /// connection has taken them, or the application learns they ended.
    held_unsubscribes: Vec<RequestId>,
}

impl Move {
    fn reads_current(&self) -> bool {
        self.deadline.borrow().is_none()
    }
}

struct Router {
    session: Arc<SessionContext>,
    reconnect: Arc<dyn ClientEndpoint>,
    url: String,
    closed_sender: watch::Sender<Option<TransportClose>>,
    session_span: Span,
}

impl Router {
    async fn route(mut self, mut current: Live) {
        let mut previous: Option<Previous> = None;
        let mut moving: Option<Move> = None;
        let mut violation_reported = false;
        loop {
            tokio::select! {
                event = current.events.recv(), if moving.as_ref().is_none_or(Move::reads_current) => match event {
                    Some(SessionEvent::GoAway(go_away)) => {
                        if moving.is_none() {
                            if !go_away.new_session_uri().is_empty() {
                                self.url = go_away.new_session_uri().to_string();
                            }
                            tracing::info!(url = %self.url, "GOAWAY received; migrating the session");
                            moving = Some(self.start_move(&current, None));
                        }
                    }
                    Some(SessionEvent::Disconnected()) | None => {
                        let close = current.connection.transport.closed().await;
                        let reconnects = self.reconnects(&current.connection, &close).await;
                        match &moving {
                            None if !reconnects => {
                                self.finish(&current, previous.take()).await;
                                return;
                            }
                            None => {
                                tracing::info!(transport_close = %close, url = %self.url, "connection lost; reconnecting");
                                moving = Some(self.start_move(&current, Some(RECONNECT_LIMIT)));
                            }
                            Some(following) => {
                                let limit = if reconnects {
                                    tracing::info!(url = %self.url, "connection closed after GOAWAY; reconnecting");
                                    RECONNECT_LIMIT
                                } else {
                                    Duration::ZERO
                                };
                                following.deadline.send_replace(Some(executor::now() + limit));
                            }
                        }
                    }
                    Some(SessionEvent::PublishDone(handler)) => {
                        let request_id = current.connection.logical_request_id(handler.request_id());
                        // Once told the subscription ended, the application may be
                        // PUBLISHed its track again on the connection being moved to.
                        if let Some(migrating) = self.session.migrating_connection() {
                            migrating.control.release_sent_track(request_id.get());
                        }
                        current.connection.stop_serving(request_id);
                        self.session.note_served_changed();
                        forward(&self.session, SessionEvent::PublishDone(handler.with_request_id(request_id.get())));
                    }
                    Some(SessionEvent::Unsubscribe(handler)) => match moving.as_mut() {
                        Some(moving) if holds_unsubscribe(&current.connection, &handler) => {
                            moving.held_unsubscribes.push(handler.subscribe_id());
                        }
                        _ => unsubscribed(&self.session, &current.connection, handler),
                    },
                    Some(event) => {
                        violation_reported |= matches!(event, SessionEvent::ProtocolViolation());
                        forward_from(&self.session, &current.connection, event);
                    }
                },
                signal = previous_signal(previous.as_mut()) => match signal {
                    PreviousSignal::Released => {
                        if let Some(previous) = previous.take() {
                            tracing::debug!("closing the previous connection");
                            self.retire(previous).await;
                        }
                    }
                    PreviousSignal::Event(Some(SessionEvent::GoAway(_) | SessionEvent::ProtocolViolation())) => {}
                    PreviousSignal::Event(Some(SessionEvent::Disconnected()) | None) => {
                        if let Some(previous) = previous.take() {
                            tracing::debug!("the previous connection was closed");
                            self.retire(previous).await;
                        }
                    }
                    PreviousSignal::Event(Some(SessionEvent::PublishDone(handler))) => {
                        let Some(moved_from) = previous.as_ref() else {
                            continue;
                        };
                        let request_id = moved_from.live.connection.logical_request_id(handler.request_id());
                        moved_from.live.connection.stop_serving(request_id);
                        self.session.note_served_changed();
                        if current.connection.wire_request_id(request_id).is_none() {
                            forward(&self.session, SessionEvent::PublishDone(handler.with_request_id(request_id.get())));
                        }
                    }
                    PreviousSignal::Event(Some(SessionEvent::PublishNamespaceDone(handler))) => {
                        if previous.is_some()
                            && !current
                                .connection
                                .announces_namespace(&handler.track_namespace)
                        {
                            forward(&self.session, SessionEvent::PublishNamespaceDone(handler));
                        }
                    }
                    PreviousSignal::Event(Some(event)) => {
                        if let Some(moved_from) = previous.as_ref() {
                            forward_from(&self.session, &moved_from.live.connection, event);
                        }
                    }
                },
                migrated = optional(moving.as_mut().map(|moving| &mut moving.migrated)) => {
                    let Some(ended) = moving.take() else {
                        continue;
                    };
                    let read_current = ended.reads_current();
                    match migrated {
                        Ok(migrated) => {
                            if let Some(older) = previous.take() {
                                self.retire(older).await;
                            }
                            let moved_from = Previous {
                                live: std::mem::replace(&mut current, migrated.live),
                                released: migrated.released,
                                staying: migrated.staying,
                                dropped: migrated.dropped,
                            };
                            self.unsubscribe_held(&moved_from.live.connection, ended.held_unsubscribes);
                            if moved_from.live.connection.closed_locally() {
                                current.connection.close(TerminationErrorCode::NoError, "");
                                // Its watcher may not have reported the violation
                                // yet, and nothing reads it from here on.
                                if !violation_reported
                                    && moved_from.live.connection.closed_for_violation.load(Ordering::SeqCst)
                                {
                                    forward(&self.session, SessionEvent::ProtocolViolation());
                                }
                                self.retire(moved_from).await;
                                self.finish(&current, None).await;
                                return;
                            }
                            if read_current {
                                previous = Some(moved_from);
                                tracing::info!("moved to the new connection");
                            } else {
                                self.retire(moved_from).await;
                                tracing::info!("reconnected");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = format!("{error:#}"), "migration failed; staying on the current connection");
                            self.unsubscribe_held(&current.connection, ended.held_unsubscribes);
                            if !read_current {
                                self.finish(&current, previous.take()).await;
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    fn start_move(&self, current: &Live, limit: Option<Duration>) -> Move {
        let (deadline, deadline_receiver) =
            watch::channel(limit.map(|limit| executor::now() + limit));
        Move {
            migrated: Box::pin(reconnect(
                self.session.clone(),
                self.reconnect.clone(),
                self.url.clone(),
                current.connection.successor(),
                self.session_span.clone(),
                deadline_receiver,
            )),
            deadline,
            held_unsubscribes: Vec::new(),
        }
    }

    fn unsubscribe_held(&self, connection: &Arc<Connection>, held: Vec<RequestId>) {
        for wire_request_id in held {
            // A new handler carries the generation of the connection the move
            // ended on, so that the application does not send the PUBLISH the
            // new server refused there once more.
            unsubscribed(
                &self.session,
                connection,
                UnsubscribeHandler::new(self.session.clone(), wire_request_id),
            );
        }
    }

    async fn reconnects(&self, connection: &Connection, close: &TransportClose) -> bool {
        if connection.closed_locally() {
            return false;
        }
        let Some(code) = close.code else {
            return true;
        };
        let version = connection.control.version();
        let closed_with =
            |termination: TerminationErrorCode| version.termination_code(termination) == code;
        if connection.go_away_received()
            && (closed_with(TerminationErrorCode::GoawayTimeout)
                || closed_with(TerminationErrorCode::NoError))
        {
            return true;
        }
        closed_with(TerminationErrorCode::ExpiredAuthToken)
            && self.reconnect.clone().yields_new_token().await
    }

    async fn retire(&self, previous: Previous) {
        let connection = &previous.live.connection;
        connection.close(TerminationErrorCode::NoError, "");
        for request_id in previous.staying {
            let Some(wire_request_id) = connection.wire_request_id(request_id) else {
                continue;
            };
            if !connection.end_subscription(wire_request_id) {
                continue;
            }
            self.session
                .end_subscription(connection, wire_request_id)
                .await;
            tracing::info!(
                request_id = request_id.get(),
                "subscription the new connection did not accept ended with the previous one"
            );
            forward(&self.session, ended_going_away(request_id));
        }
        for request_id in previous.dropped {
            forward(&self.session, ended_going_away(request_id));
        }
        self.session.forget_previous(connection);
        report_ended_requests(&self.session, connection);
    }

    async fn finish(&self, current: &Live, previous: Option<Previous>) {
        if let Some(previous) = previous {
            self.retire(previous).await;
        }
        let close = current.connection.transport.closed().await;
        self.session.end_moves();
        self.closed_sender.send_replace(Some(close));
        forward(&self.session, SessionEvent::Disconnected());
    }
}

fn forward(session: &SessionContext, event: SessionEvent) {
    let _ = session.event_sender.send(event);
}

/// A peer can update or end a PUBLISH immediately after PUBLISH_OK.
/// By the time the router drains the queue, carry has mapped its wire ID.
fn forward_from(session: &SessionContext, connection: &Arc<Connection>, event: SessionEvent) {
    match event {
        SessionEvent::Unsubscribe(handler) => unsubscribed(session, connection, handler),
        SessionEvent::SubscribeUpdate(handler) => {
            let id = connection.logical_request_id(handler.subscription_request_id());
            forward(
                session,
                SessionEvent::SubscribeUpdate(handler.with_subscription_request_id(id.get())),
            );
        }
        SessionEvent::FetchCancel(handler) => {
            connection.stop_serving(LogicalId::new(handler.request_id()));
            session.note_served_changed();
            forward(session, SessionEvent::FetchCancel(handler));
        }
        event => forward(session, event),
    }
}

/// Whether an UNSUBSCRIBE of this side's PUBLISH waits for the move under way
/// to end. Draft-14 holds none: the track stays reachable by SUBSCRIBE through
/// its announced namespace.
fn holds_unsubscribe(connection: &Connection, handler: &UnsubscribeHandler) -> bool {
    connection.control.version() != Version::Draft14
        && connection.control.wrote_request_id(handler.subscribe_id())
}

fn unsubscribed(
    session: &SessionContext,
    connection: &Arc<Connection>,
    handler: UnsubscribeHandler,
) {
    let request_id = connection.logical_request_id(handler.subscribe_id());
    connection.stop_serving(request_id);
    session.note_served_changed();
    if session.leave_publish_subscription(request_id, connection) {
        return;
    }
    forward(
        session,
        SessionEvent::Unsubscribe(handler.with_request_id(request_id.get())),
    );
}

/// What the application gets for a subscription that does not survive a move.
fn ended_going_away(request_id: LogicalId) -> SessionEvent {
    SessionEvent::PublishDone(PublishDoneHandler::new(
        request_id.get(),
        PublishDoneCode::GoingAway,
        0,
        String::new(),
    ))
}

fn report_ended_requests(session: &Arc<SessionContext>, connection: &Connection) {
    let ended_publish_subscriptions = session.forget_connection(connection);
    for (request_id, request) in connection.take_served() {
        let event = match request {
            ServedRequest::Subscribe | ServedRequest::OutgoingPublish => SessionEvent::Unsubscribe(
                UnsubscribeHandler::new(session.clone(), request_id.get()),
            ),
            ServedRequest::Publish => SessionEvent::PublishDone(PublishDoneHandler::new(
                request_id.get(),
                PublishDoneCode::GoingAway,
                0,
                String::new(),
            )),
            ServedRequest::Fetch => SessionEvent::FetchCancel(FetchCancelHandler::for_request(
                session.clone(),
                request_id.get(),
            )),
        };
        forward(session, event);
    }
    for request_id in ended_publish_subscriptions {
        forward(
            session,
            SessionEvent::Unsubscribe(UnsubscribeHandler::new(session.clone(), request_id.get())),
        );
    }
}

/// Requests the application answers on the connection being migrated go to it
/// once the attempt starts the connection's tasks, so a peer waiting for those
/// answers cannot hold the migration. Namespace events, follow-ups and life
/// cycle events stay for the router after the move commits, in order.
fn forward_migrating_event(
    session: &SessionContext,
    connection: &Arc<Connection>,
    events: &mut Events,
    event: SessionEvent,
) -> anyhow::Result<()> {
    match event {
        SessionEvent::Subscribe(_)
        | SessionEvent::Publish(_)
        | SessionEvent::Fetch(_)
        | SessionEvent::TrackStatus(_) => forward_from(session, connection, event),
        event => {
            events.defer(event);
            if events.deferred.len() > MAX_DEFERRED_EVENTS {
                anyhow::bail!(
                    "more than {MAX_DEFERRED_EVENTS} events deferred while the migration waits for its answers"
                );
            }
        }
    }
    Ok(())
}

// Only 64-bit pointers make `Event` large enough for the lint.
#[cfg_attr(
    not(target_arch = "wasm32"),
    expect(
        clippy::large_enum_variant,
        reason = "a select! result that is matched right away, never stored"
    )
)]
enum PreviousSignal {
    Event(Option<SessionEvent>),
    Released,
}

async fn previous_signal(previous: Option<&mut Previous>) -> PreviousSignal {
    let Some(previous) = previous else {
        return std::future::pending().await;
    };
    tokio::select! {
        event = previous.live.events.recv() => PreviousSignal::Event(event),
        () = &mut previous.released => PreviousSignal::Released,
    }
}

async fn optional<F: Future + Unpin>(future: Option<&mut F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

async fn reconnect(
    session: Arc<SessionContext>,
    reconnect: Arc<dyn ClientEndpoint>,
    url: String,
    lineage: Lineage,
    session_span: Span,
    mut deadline: watch::Receiver<Option<Duration>>,
) -> anyhow::Result<Migrated> {
    let mut delay = RECONNECT_FIRST_DELAY;
    let mut token_retried = false;
    loop {
        let (event_sender, events) = session_events::channel();
        let connecting = reconnect
            .clone()
            .connect(url.clone(), lineage.clone(), event_sender);
        let attempt = migrate(
            session.clone(),
            connecting,
            events,
            &url,
            session_span.clone(),
        );
        let limit = *deadline.borrow();
        let attempted = match limit {
            Some(limit) => executor::timeout(limit.saturating_sub(executor::now()), attempt)
                .await
                .unwrap_or_else(|()| Err(anyhow::anyhow!("gave up reconnecting to {url}"))),
            None => attempt.await,
        };
        let error = match attempted {
            Ok(migrated) => return Ok(migrated),
            Err(error) => error,
        };
        if refuses_token(&error) {
            if token_retried {
                return Err(error);
            }
            token_retried = true;
        }
        tracing::debug!(error = format!("{error:#}"), "reconnect attempt failed");
        let retry_at = executor::now() + delay;
        tokio::select! {
            () = executor::sleep(delay) => {}
            _ = deadline.wait_for(Option::is_some) => {}
        }
        if deadline.borrow().is_some_and(|limit| retry_at >= limit) {
            return Err(error.context("gave up reconnecting"));
        }
        executor::sleep(retry_at.saturating_sub(executor::now())).await;
        delay = (delay * 2).min(RECONNECT_MAX_DELAY);
    }
}

async fn migrate(
    session: Arc<SessionContext>,
    connecting: BoxFuture<anyhow::Result<(Connection, ControlReceiver)>>,
    events: SessionEventReceiver,
    url: &str,
    session_span: Span,
) -> anyhow::Result<Migrated> {
    let (connection, control_receiver) = executor::timeout(MIGRATION_TIMEOUT, connecting)
        .await
        .map_err(|()| anyhow::anyhow!("connecting to {url} timed out"))?
        .with_context(|| format!("cannot connect to {url}"))?;
    // On wasm32 the browser transport is !Send, but the connection is shared
    // with the native build, where its tasks run on a multi-threaded executor.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    let connection = Arc::new(connection);
    let mut attempt = Attempt::new(session.clone(), connection.clone());
    // The writer lock waits for in-flight outbound requests to be answered
    // and recorded before the snapshot, and keeps new ones from starting
    // until the move commits.
    let carried_lock = session
        .carried
        .as_ref()
        .context("a session that follows GOAWAY carries its requests")?;
    #[cfg(test)]
    session.update_steps.before(UpdateStep::MigrateWait).await;
    let mut migrating = carried_lock.write().await;
    #[cfg(test)]
    session
        .update_steps
        .before(UpdateStep::MigrateAcquire)
        .await;
    let publishes = session.publish_subscription_requests();
    for (request_id, track_namespace, track_name, _) in &publishes {
        connection.control.reserve_sent_track(
            request_id.get(),
            SubscriptionRequest::Publish,
            (track_namespace.clone(), track_name.clone()),
        );
    }
    let moved_from = session.connection();
    let carried = migrating.get_mut().expect("carried requests poisoned");
    for (request_id, subscription) in &carried.subscriptions {
        connection.control.reserve_sent_track(
            request_id.get(),
            SubscriptionRequest::Subscribe,
            (
                subscription.track_namespace.clone(),
                subscription.track_name.clone(),
            ),
        );
        // Asked after reserving: a PUBLISH_DONE releases the reservation from
        // the router, and one that came before has ended the subscription.
        let filter_type = subscription.option.filter_type;
        if resumption(&moved_from, *request_id, filter_type)
            .await
            .is_err()
        {
            connection.control.release_sent_track(request_id.get());
        }
    }
    let tasks = ConnectionTasks::run(&session, &connection, control_receiver, &session_span);
    let mut events = Events::new(events);
    let mut work = Box::pin(async {
        let deadline = executor::now() + MIGRATION_TIMEOUT;
        #[cfg(test)]
        session
            .namespace_steps
            .before(NamespaceStep::MigrateFinish)
            .await;
        let carried = migrating.get_mut().expect("carried requests poisoned");
        let moved_from = session.connection();
        // A SUBSCRIBE_TRACKS whose Range Filters the new server does not take
        // is not sent without them. Draft-14 sends none to begin with.
        let dropped: Vec<LogicalId> = carried
            .namespaces
            .iter()
            .filter(|(_, (_, _, option))| {
                !option.range_filters.is_empty() && connection.control.version() != Version::Draft14
            })
            .filter_map(|(request_id, (namespace, _, option))| {
                let error = connection
                    .control
                    .check_filter_ranges(option.range_filters.range_count())
                    .err()?;
                tracing::warn!(
                    request_id = request_id.get(),
                    track_namespace_prefix = %namespace,
                    %error,
                    "the new connection does not take the subscription's filters; it ends"
                );
                Some(*request_id)
            })
            .collect();
        let resent = || {
            carried
                .namespaces
                .iter()
                .filter(|(request_id, _)| !dropped.contains(request_id))
        };
        // draft-23 lets subscriptions to a prefix overlap, so each distinct one
        // is sent again with its own option; before it, one request stands for
        // all of a namespace's.
        let namespace_subscriptions: Vec<_> = if connection.control.version() == Version::Draft23 {
            let mut distinct: Vec<(
                LogicalId,
                &TrackNamespace,
                NamespaceInterest,
                &SubscribeTracksOption,
            )> = Vec::new();
            for (request_id, (namespace, interest, option)) in resent() {
                let sent = distinct
                    .iter_mut()
                    .find(|(_, sent, sent_interest, sent_option)| {
                        *sent == namespace
                            && sent_interest == interest
                            && (!interest.includes_tracks() || *sent_option == option)
                    });
                match sent {
                    // The latest names the shared request, as before the move.
                    Some(sent) => sent.0 = *request_id,
                    None => distinct.push((*request_id, namespace, *interest, option)),
                }
            }
            distinct
        } else {
            let mut merged: BTreeMap<
                &TrackNamespace,
                (LogicalId, NamespaceInterest, &SubscribeTracksOption),
            > = BTreeMap::new();
            for (request_id, (namespace, interest, option)) in resent() {
                merged
                    .entry(namespace)
                    .and_modify(|(carried_id, carried, carried_option)| {
                        *carried_id = *request_id;
                        *carried = carried.with(*interest);
                        if interest.includes_tracks() {
                            *carried_option = option;
                        }
                    })
                    .or_insert((*request_id, *interest, option));
            }
            merged
                .into_iter()
                .map(|(namespace, (request_id, interest, option))| {
                    (request_id, namespace, interest, option)
                })
                .collect()
        };
        for (request_id, namespace, interest, option) in namespace_subscriptions {
            for request in connection.control.namespace_requests(interest) {
                retry_until(deadline, || {
                    send_subscribe_namespace(
                        &connection,
                        request_id,
                        namespace.clone(),
                        request,
                        option,
                    )
                })
                .await
                .with_context(|| {
                    format!(
                        "SUBSCRIBE_NAMESPACE {namespace} ({request:?}) on the new connection failed"
                    )
                })?;
            }
        }
        for (request_id, namespace) in carried.published_namespaces() {
            retry_until(deadline, || async {
                let pending = send_publish_namespace(
                    &connection,
                    namespace.clone(),
                    OutgoingRequest::PublishNamespace,
                )
                .await?;
                connection.carry(*request_id, pending.request_id);
                pending.accepted().await
            })
            .await
            .with_context(|| {
                format!("PUBLISH_NAMESPACE {namespace} on the new connection failed")
            })?;
        }
        for (request_id, track_namespace, track_name, option) in &publishes {
            if !session.has_publish_subscription(*request_id) {
                session.take_ended_publish(*request_id);
                connection.control.release_sent_track(request_id.get());
                continue;
            }
            let sent = send_publish(&connection, track_namespace, track_name, option).await;
            connection.control.release_sent_track(request_id.get());
            match sent {
                Ok((publish_ok, track_alias)) => {
                    connection.carry(*request_id, publish_ok.request_id);
                    let added = session.add_publish_subscription_target(
                        *request_id,
                        PublishSubscriptionTarget {
                            connection: Arc::downgrade(&connection),
                            track_alias,
                            request_id: publish_ok.request_id,
                        },
                    );
                    if !added {
                        let done = session
                            .take_ended_publish(*request_id)
                            .unwrap_or_else(PublishDoneInfo::track_ended);
                        if let Err(error) = connection
                            .control
                            .notify_end(Notification::PublishDone {
                                request_id: publish_ok.request_id,
                                code: done.code,
                                stream_count: 0,
                                reason: done.error_reason,
                            })
                            .await
                        {
                            tracing::warn!(
                                request_id = publish_ok.request_id,
                                %track_namespace,
                                %track_name,
                                %error,
                                "PUBLISH_DONE for an ended carried PUBLISH not sent"
                            );
                        }
                    }
                }
                // draft-23 §3.1: the peer's SUBSCRIBE of the track crossed
                // the PUBLISH and delivers it.
                Err(RequestFailure::DuplicateSubscription) => tracing::debug!(
                    track_namespace = %track_namespace,
                    track_name = %track_name,
                    "carried PUBLISH crossed a SUBSCRIBE of its track"
                ),
                Err(error) => tracing::warn!(
                    track_namespace = %track_namespace,
                    track_name = %track_name,
                    %error,
                    "the new connection did not accept the PUBLISH; the track stays on the previous one"
                ),
            }
        }
        let subscriptions: Vec<(LogicalId, &CarriedSubscription)> = carried
            .subscriptions
            .iter()
            .map(|(request_id, subscription)| (*request_id, subscription))
            .collect();
        #[cfg(test)]
        {
            let carried = carried.subscriptions.values().next().map_or(
                UpdateCarried {
                    present: false,
                    forward: false,
                    priority: 0,
                    filter_end: 0,
                    filter_start: 0,
                },
                |subscription| UpdateCarried {
                    present: true,
                    forward: subscription.option.forward,
                    priority: subscription.option.subscriber_priority,
                    filter_end: subscription.option.filter_type.update_end_group(),
                    filter_start: match subscription.option.filter_type {
                        FilterType::AbsoluteStart { location }
                        | FilterType::AbsoluteRange { location, .. } => location.group_id,
                        FilterType::LargestObject | FilterType::NextGroupStart => 0,
                    },
                },
            );
            session
                .update_steps
                .before(UpdateStep::MigrateRead { carried })
                .await;
        }
        let carried_over = join_all(subscriptions.into_iter().map(|(request_id, subscription)| {
            let (moved_from, connection) = (&moved_from, &connection);
            async move {
                let carried =
                    carry_subscription(moved_from, connection, request_id, subscription, deadline)
                        .await;
                connection.control.release_sent_track(request_id.get());
                carried
            }
        }))
        .await;
        let mut staying = Vec::new();
        let mut moving_tracks = Vec::new();
        let mut ending = Vec::new();
        for (request_id, outcome) in carried_over {
            match outcome {
                Carried::Moved(track) => moving_tracks.push(track),
                Carried::Ends(subscription) => ending.push(subscription),
                Carried::Stays => staying.push(request_id),
                Carried::Gone => {
                    carried.subscriptions.remove(&request_id);
                }
            }
        }
        #[cfg(test)]
        session
            .update_steps
            .before(UpdateStep::MigrateResubscribed)
            .await;
        for request_id in &dropped {
            carried.namespaces.remove(request_id);
        }
        session.move_to(connection.clone());
        attempt.commit();
        drop(migrating);
        let session_for_release = session.clone();
        let released: BoxFuture<()> = Box::pin(async move {
            let grace = async {
                let covered = cut_over_or_idle(&moved_from, &moving_tracks);
                let _ = executor::timeout(CUTOVER_LIMIT, covered).await;
                executor::sleep(PREVIOUS_CONNECTION_GRACE).await;
            };
            let moving = async {
                if moving_tracks.is_empty() {
                    return;
                }
                tokio::select! {
                    () = grace => {}
                    () = release_when_quiet(&moved_from, &moving_tracks) => {}
                }
            };
            let ending = join_all(
                ending
                    .iter()
                    .map(|subscription| subscription.drain(&moved_from)),
            );
            tokio::join!(moving, ending);
            session_for_release.unserved(&moved_from).await;
        });
        Ok::<_, anyhow::Error>((staying, dropped, released))
    });
    let mut events_open = true;
    let (staying, dropped, released) = loop {
        tokio::select! {
            result = &mut work => break result?,
            event = events.receiver.recv(), if events_open => match event {
                Some(event) => forward_migrating_event(&session, &connection, &mut events, event)?,
                None => events_open = false,
            }
        }
    };
    drop(work);
    Ok(Migrated {
        live: Live {
            connection,
            events,
            _tasks: tasks,
        },
        staying,
        dropped,
        released,
    })
}

/// A carried subscription as the previous connection holds it.
struct PreviousSubscription {
    request_id: RequestId,
    open_subgroups: OpenSubgroups,
}

impl PreviousSubscription {
    /// Returns once the previous connection is no longer needed for a
    /// subscription that ends there.
    async fn drain(&self, moved_from: &Connection) {
        if moved_from.subscription_ended(self.request_id) {
            // PublishDoneExpiryTask removes the receiver once the streams
            // PUBLISH_DONE counts have arrived, or after its grace period.
            moved_from.receiver_removed(self.request_id).await;
        } else {
            // A finished AbsoluteRange.
            let _ = executor::timeout(CUTOVER_LIMIT, self.open_subgroups.all_ended()).await;
        }
    }
}

struct MovingTrack {
    cutover: Arc<std::sync::Mutex<GroupCutover>>,
    previous_open: OpenSubgroups,
}

impl MovingTrack {
    fn changed(&self) -> executor::BoxFuture<()> {
        let mut open = self.previous_open.changes();
        let mut cutover = lock_ignoring_poison(&self.cutover).changes();
        Box::pin(async move {
            tokio::select! {
                _ = open.changed() => {}
                _ = cutover.changed() => {}
            }
        })
    }

    fn is_idle(&self) -> bool {
        self.previous_open.is_empty() && !lock_ignoring_poison(&self.cutover).previous_owes_group()
    }

    fn is_cut_over(&self) -> bool {
        lock_ignoring_poison(&self.cutover).is_cut_over()
    }
}

fn any_changed(tracks: &[MovingTrack]) -> impl Future<Output = ()> + use<> {
    select_all(tracks.iter().map(MovingTrack::changed)).map(drop)
}

async fn cut_over_or_idle(moved_from: &Connection, tracks: &[MovingTrack]) {
    loop {
        let changed = any_changed(tracks);
        {
            let _sinks = moved_from.object_sinks.lock().await;
            if tracks
                .iter()
                .all(|track| track.is_cut_over() || track.is_idle())
            {
                return;
            }
        }
        changed.await;
    }
}

async fn release_when_quiet(moved_from: &Connection, tracks: &[MovingTrack]) {
    loop {
        let changed = any_changed(tracks);
        let idle = {
            let _sinks = moved_from.object_sinks.lock().await;
            tracks.iter().all(MovingTrack::is_idle)
        };
        if !idle {
            changed.await;
            continue;
        }
        if executor::timeout(PREVIOUS_CONNECTION_QUIET, changed)
            .await
            .is_err()
        {
            return;
        }
    }
}

enum Carried {
    Moved(MovingTrack),
    Ends(PreviousSubscription),
    Stays,
    Gone,
}

async fn carry_subscription(
    moved_from: &Connection,
    connection: &Arc<Connection>,
    request_id: LogicalId,
    subscription: &CarriedSubscription,
    deadline: Duration,
) -> (LogicalId, Carried) {
    let filter_type = subscription.option.filter_type;
    let (previous, filter_type) = match resumption(moved_from, request_id, filter_type).await {
        Ok(resumption) => resumption,
        Err(carried) => return (request_id, carried),
    };
    let option = SubscribeOption {
        filter_type,
        ..subscription.option.clone()
    };
    let previous_request_id = previous.request_id;
    let subscribing = retry_until(deadline, || {
        send_carried_subscribe(
            connection,
            &subscription.track_namespace,
            &subscription.track_name,
            &option,
        )
    });
    // A PUBLISH_DONE from the previous connection gives the SUBSCRIBE up,
    // which withdraws one the new connection has not answered. An answer that
    // is there as well counts first: what the new server sends would be lost.
    let subscribed = tokio::select! {
        biased;
        subscribed = subscribing => subscribed,
        () = moved_from.subscription_end(previous_request_id) => {
            return (request_id, Carried::Ends(previous));
        }
    };
    let subscribe_ok = match subscribed {
        Ok((subscribe_ok, response)) => {
            response.accept();
            subscribe_ok
        }
        Err(error) => {
            tracing::warn!(
                track_namespace = %subscription.track_namespace,
                track_name = %subscription.track_name,
                %error,
                "the new connection did not accept the subscription; it stays on the previous one"
            );
            return (request_id, Carried::Stays);
        }
    };
    let largest = subscribe_ok.content_exists.largest();
    let start = option.filter_type.start_location(largest);
    let Some(CutoverStart {
        logical_alias,
        sender,
        shared: cutover,
    }) = moved_from
        .start_cutover(
            previous_request_id,
            first_whole_group(&filter_type, &subscribe_ok.content_exists).unwrap_or(u64::MAX),
        )
        .await
    else {
        let _ = connection
            .control
            .notify(Notification::Unsubscribe(Unsubscribe {
                request_id: subscribe_ok.request_id,
            }))
            .await;
        return (request_id, Carried::Gone);
    };
    connection.carry_subscription(request_id, subscribe_ok.request_id, start);
    if let Err(code) = connection
        .install_receiver(
            subscribe_ok.track_alias,
            SinkReceiver {
                request_id: subscribe_ok.request_id,
                sender,
                logical_alias,
                newest_group: None,
                cutover: Some(SinkCutover {
                    shared: cutover.clone(),
                    previous: false,
                }),
                open_subgroups: OpenSubgroups::new(),
                default_publisher_priority: connection
                    .control
                    .default_publisher_priority(subscribe_ok.request_id),
                arrived_streams: watch::Sender::new(0),
            },
        )
        .await
    {
        tracing::error!(
            error_code = ?code,
            "SUBSCRIBE_OK reused an in-use track alias on the new connection"
        );
        return (request_id, Carried::Stays);
    }
    (
        request_id,
        Carried::Moved(MovingTrack {
            cutover,
            previous_open: previous.open_subgroups,
        }),
    )
}

/// The previous subscription and filter a carried subscription is
/// subscribed again from, or its outcome when no SUBSCRIBE is sent for it.
async fn resumption(
    moved_from: &Connection,
    request_id: LogicalId,
    filter_type: FilterType,
) -> Result<(PreviousSubscription, FilterType), Carried> {
    let previous_request_id = moved_from
        .wire_request_id(request_id)
        .ok_or(Carried::Gone)?;
    let (newest_group, previous_open) = moved_from
        .receiver_progress(previous_request_id)
        .await
        .ok_or(Carried::Gone)?;
    let previous = PreviousSubscription {
        request_id: previous_request_id,
        open_subgroups: previous_open,
    };
    // The application was told an ended one is over; only its streams are left.
    if moved_from.subscription_ended(previous_request_id) {
        return Err(Carried::Ends(previous));
    }
    match resumed_filter(filter_type, newest_group) {
        Some(filter_type) => Ok((previous, filter_type)),
        None => Err(Carried::Ends(previous)),
    }
}

fn resumed_filter(filter_type: FilterType, newest: Option<u64>) -> Option<FilterType> {
    match filter_type {
        FilterType::AbsoluteRange { end_group, .. }
            if newest.is_some_and(|newest| newest >= end_group) =>
        {
            None
        }
        FilterType::AbsoluteRange {
            location,
            end_group,
        } => Some(FilterType::AbsoluteRange {
            location: newest.map_or(location, |newest| {
                location.max(Location {
                    group_id: newest + 1,
                    object_id: 0,
                })
            }),
            end_group,
        }),
        _ => Some(FilterType::NextGroupStart),
    }
}

fn first_whole_group(filter_type: &FilterType, content_exists: &ContentExists) -> Option<u64> {
    let largest = content_exists.largest();
    let start = filter_type.start_location(largest)?;
    let first = match largest {
        Some(largest) => start.max(largest.next()?),
        None => start,
    };
    match first.object_id {
        0 => Some(first.group_id),
        _ => first.group_id.checked_add(1),
    }
}

async fn retry_until<T, F, R>(deadline: Duration, mut request: F) -> Result<T, RequestFailure>
where
    F: FnMut() -> R,
    R: Future<Output = Result<T, RequestFailure>>,
{
    loop {
        match request().await {
            Err(RequestFailure::Rejected { .. }) if executor::now() + RETRY_INTERVAL < deadline => {
                executor::sleep(RETRY_INTERVAL).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use crate::namespace::SubscribeTracksOption;
    use crate::TrackName;
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
        FilterTarget, RangeFilter, RangeFilterChange, RangeFilterUpdate, RangeFilters,
    };
    use bytes::Bytes;

    use std::sync::atomic::{AtomicU64, Ordering};

    use futures::FutureExt;
    use tokio::sync::mpsc;

    use crate::{
        AuthorizationToken, AuthorizationTokenSource, CertificateVerification, ClientConfig,
        Endpoint, NATIVE, RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription,
        TerminationErrorCode, TrackReader, TrackWriter,
        fetch::{Fetch, FetchDataSender, FetchOption, FetchParams},
        modules::{
            moqt::{
                control_plane::control_messages::messages::subscribe_update::SubscribeUpdate,
                domains::session_creator::SetupRejected,
                version::{Version, track_subscriptions::refuse_duplicate},
            },
            test_support::{
                DISCONNECT_TIMEOUT, DRAFTS, HANDSHAKE_TIMEOUT, accept_namespace, accept_publish,
                client_with_config, connect_in_memory, connected_sessions_following_go_away,
                connection_wrapper::ConnectionWrapper, data_receiver, datagram_object,
                in_memory_connection, in_memory_transports, live_filter, location,
                native_client_with_config, next_datagram, next_event, next_subgroup, open_subgroup,
                scripted_endpoint::ScriptedEndpoint, self_signed_server_config, send_payload,
                send_without_waiting, sent_update, slow_udp_path, spawn_native_server,
                spawn_native_server_handshake, spawn_native_server_handshake_offering,
                spawn_server, spawn_server_advertising, subscribe_namespace_accepted,
                subscribed_track_reader, try_open_subgroup, try_send_payload, within,
            },
        },
        namespace::{NamespaceInterest, PublishNamespaceHandler, SubscribeNamespaceHandler},
        object::{
            ContentExists, ExtensionHeaders, ForwardingPreference, Location, MalformedTrackError,
            Object, ObjectStatus, StreamDataSenderFactory, StreamReceiveError, TrackData,
        },
        publish::{
            GroupBoundary, OriginalPublisher, OutgoingObject, PublishDoneCode, PublishHandler,
            PublishOption, Retention,
        },
        server::{Handshake, ServerConfig},
        subscribe::{FilterType, SubscribeHandler, SubscribeOption, SubscribeUpdateHandler},
    };

    const NO_EVENT_TIMEOUT: Duration = Duration::from_millis(500);

    use super::*;
    use crate::modules::transport::transport_connection::{BoxedConnection, TransportClose};

    /// A transport whose `closed` is not ready on its first poll, as in a
    /// browser.
    #[derive(Debug)]
    struct ClosedOnASecondPoll(BoxedConnection);

    #[async_trait::async_trait]
    impl ConnectionWrapper for ClosedOnASecondPoll {
        fn inner(&self) -> &BoxedConnection {
            &self.0
        }

        async fn closed(&self) -> TransportClose {
            tokio::task::yield_now().await;
            self.0.closed().await
        }
    }

    #[test]
    fn the_first_whole_group_follows_a_largest_object_with_the_largest_object_id() {
        // Arrange
        let content_exists = ContentExists::True {
            location: location(4, u64::MAX),
        };

        // Act
        let first = first_whole_group(&FilterType::LargestObject, &content_exists);

        // Assert
        assert_eq!(first, Some(5));
    }

    #[test]
    fn a_subscription_after_the_last_location_has_no_whole_group() {
        // Arrange
        let content_exists = ContentExists::True {
            location: Location::MAX,
        };
        let filter_types = [
            FilterType::LargestObject,
            FilterType::NextGroupStart,
            FilterType::AbsoluteStart {
                location: location(0, 0),
            },
        ];

        // Act
        let firsts =
            filter_types.map(|filter_type| first_whole_group(&filter_type, &content_exists));

        // Assert
        assert_eq!(firsts, [None, None, None]);
    }

    fn following_go_away() -> ClientConfig {
        ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            follow_go_away: true,
            ..ClientConfig::default()
        }
    }

    async fn connect(port: u16, version: Version) -> Session {
        let client = client_with_config(following_go_away(), version);
        within(async {
            client
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await
        .unwrap()
    }

    #[derive(Clone, Copy)]
    struct Hop {
        from: Version,
        to: Version,
    }

    impl Hop {
        fn within(version: Version) -> Self {
            Self {
                from: version,
                to: version,
            }
        }
    }

    const DRAFT18_TO_DRAFT14: Hop = Hop {
        from: Version::Draft18,
        to: Version::Draft14,
    };
    const DRAFT14_TO_DRAFT18: Hop = Hop {
        from: Version::Draft14,
        to: Version::Draft18,
    };

    struct Migration {
        client: Session,
        server_a: Session,
        server_b: NextServer,
    }

    struct NextServer {
        port: u16,
        accept: tokio::task::JoinHandle<Session>,
    }

    impl Migration {
        async fn connect(name: &str, hop: Hop) -> Self {
            let (port_a, accept_a) = spawn_server(&format!("{name}-a"), hop.from);
            let (port, accept) = spawn_server(&format!("{name}-b"), hop.to);
            let mut versions = vec![hop.from];
            if hop.to != hop.from {
                versions.push(hop.to);
            }
            let client = native_client_with_config(ClientConfig {
                versions,
                ..following_go_away()
            });
            let client = within(async {
                client
                    .connect(&format!("moqt://127.0.0.1:{port_a}"))
                    .await?
                    .await
            })
            .await
            .unwrap();
            let server_a = accept_a.await.unwrap();
            Self {
                client,
                server_a,
                server_b: NextServer { port, accept },
            }
        }
    }

    impl NextServer {
        async fn named_by(self, server_a: &Session) -> Session {
            server_a
                .go_away(format!("moqt://127.0.0.1:{}", self.port))
                .await
                .unwrap();
            self.accept.await.unwrap()
        }
    }

    async fn serve_subscribe(
        server: &Session,
    ) -> (StreamDataSenderFactory, FilterType, Subscription) {
        serve_subscribe_with_content(server, ContentExists::False).await
    }

    async fn serve_subscribe_with_content(
        server: &Session,
        content_exists: ContentExists,
    ) -> (StreamDataSenderFactory, FilterType, Subscription) {
        let SessionEvent::Subscribe(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE");
        };
        let track_alias = handler.ok(0, content_exists).await.unwrap();
        let subscription = handler.into_subscription(track_alias);
        (
            server.publisher().create_stream(&subscription),
            subscription.filter_type(),
            subscription,
        )
    }

    async fn subscribe(
        client: &Session,
        server: &Session,
    ) -> (Subscription, StreamDataSenderFactory, Subscription) {
        subscribe_with(client, server, SubscribeOption::default()).await
    }

    async fn subscribe_with(
        client: &Session,
        server: &Session,
        option: SubscribeOption,
    ) -> (Subscription, StreamDataSenderFactory, Subscription) {
        let mut subscriber = client.subscriber();
        let (subscription, (sender, _, served)) = tokio::join!(
            subscriber.subscribe(TrackNamespace::from(["ns"]), "track".into(), option),
            serve_subscribe(server)
        );
        (subscription.unwrap(), sender, served)
    }

    fn absolute_range(start_group: u64, end_group: u64) -> SubscribeOption {
        SubscribeOption {
            filter_type: FilterType::AbsoluteRange {
                location: location(start_group, 0),
                end_group,
            },
            ..SubscribeOption::default()
        }
    }

    async fn next_payload(reader: &mut TrackReader) -> (u64, Bytes) {
        let object = within(reader.next_object())
            .await
            .unwrap()
            .expect("track still open");
        (object.group_id, object.payload)
    }

    fn payload(group_id: u64, payload: &'static [u8]) -> (u64, Bytes) {
        (group_id, Bytes::from_static(payload))
    }

    async fn assert_moves_a_subscription_at_a_group_boundary(name: &str, hop: Hop) {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(name, hop).await;
        let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

        // Act
        let server_b = server_b.named_by(&server_a).await;
        let (sender_b, filter_b, _) = serve_subscribe(&server_b).await;
        send_payload(&mut group_1_a, b"a1-1").await;
        let previous_tail = next_payload(&mut reader).await;
        let mut group_1_b = open_subgroup(&sender_b, 1).await;
        send_payload(&mut group_1_b, b"b1-0").await;
        let mut group_2_b = open_subgroup(&sender_b, 2).await;
        send_payload(&mut group_2_b, b"b2-0").await;
        let cutover = next_payload(&mut reader).await;
        send_payload(&mut group_1_a, b"a1-2").await;
        let late_previous_tail = next_payload(&mut reader).await;
        let mut group_2_a = open_subgroup(&sender_a, 2).await;
        send_payload(&mut group_2_a, b"a2-0").await;
        send_payload(&mut group_2_b, b"b2-1").await;
        let after_cutover = next_payload(&mut reader).await;
        let previous_close = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;

        // Assert: draft-14 §3.5, draft-18 §3.6: B's group 1 and A's group 2 are dropped; A is closed with NO_ERROR
        assert_eq!(filter_b, FilterType::NextGroupStart);
        assert_eq!(previous_tail, payload(1, b"a1-1"));
        assert_eq!(cutover, payload(2, b"b2-0"));
        assert_eq!(late_previous_tail, payload(1, b"a1-2"));
        assert_eq!(after_cutover, payload(2, b"b2-1"));
        assert_eq!(
            previous_close.expect("previous connection closed").code,
            Some(0)
        );
    }

    async fn filter_of_an_update_after_go_away(name: &str, version: Version) -> Option<FilterType> {
        let (port_a, accept_a) = spawn_server(&format!("{name}-a"), version);
        let (port_b, accept_b) = spawn_server(&format!("{name}-b"), version);
        let client = connect(port_a, version).await;
        let server_a = accept_a.await.unwrap();
        let (subscription, _, _) = subscribe(&client, &server_a).await;
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let largest = ContentExists::True {
            location: location(5, 3),
        };
        let _ = serve_subscribe_with_content(&server_b, largest).await;
        let closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;
        assert!(closed.is_ok(), "the migration ends once A is closed");

        let subscriber = client.subscriber();
        sent_update(subscriber.update_forward(&subscription, false), &server_b)
            .await
            .filter()
    }

    const START_ON_B: FilterType = FilterType::AbsoluteStart {
        location: location(6, 0),
    };

    #[tokio::test]
    async fn a_draft14_update_after_go_away_repeats_the_start_the_new_server_resolved() {
        // Act
        let filter =
            filter_of_an_update_after_go_away("migration-update-14", Version::Draft14).await;

        // Assert: draft-14 §9.10 forbids moving the Start Location back
        assert_eq!(filter, Some(START_ON_B));
    }

    #[tokio::test]
    async fn a_draft18_update_after_go_away_repeats_the_start_the_new_server_resolved() {
        // Act
        let filter =
            filter_of_an_update_after_go_away("migration-update-18", Version::Draft18).await;

        // Assert: draft-18 §10.9.1 serves an earlier Start Location as a restart
        assert_eq!(filter, Some(START_ON_B));
    }

    #[tokio::test]
    async fn go_away_carries_the_range_filters_in_force() {
        // Arrange: the filters of the SUBSCRIBE, one of them replaced since
        let objects = |range| RangeFilter::new(0, FilterTarget::ObjectId, vec![range]).unwrap();
        let subgroups = RangeFilter::new(0, FilterTarget::SubgroupId, vec![0..=0]).unwrap();
        let (port_a, accept_a) =
            spawn_server_advertising("migration-filters-a", Version::Draft23, 8);
        let (port_b, accept_b) =
            spawn_server_advertising("migration-filters-b", Version::Draft23, 8);
        let client = connect(port_a, Version::Draft23).await;
        let server_a = accept_a.await.unwrap();
        let option = SubscribeOption {
            range_filters: RangeFilters::new(vec![subgroups.clone(), objects(0..=0)]).unwrap(),
            ..SubscribeOption::default()
        };
        let (subscription, _, _) = subscribe_with(&client, &server_a, option).await;
        let change = RangeFilterUpdate::new(vec![RangeFilterChange::Set(objects(1..=1))]).unwrap();
        let subscriber = client.subscriber();
        sent_update(
            subscriber.update_range_filters(&subscription, change),
            &server_a,
        )
        .await;

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let SessionEvent::Subscribe(resubscribe) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE");
        };

        // Assert
        let expected = RangeFilters::new(vec![subgroups, objects(1..=1)]).unwrap();
        assert_eq!(resubscribe.range_filters, expected);
    }

    /// A SUBSCRIBE_TRACKS with a filter the next server does not take, and one
    /// without, moved from a draft-23 server to a server speaking `to`.
    async fn go_away_from_a_subscribe_tracks_with_filters(name: &str, to: Version) {
        // Arrange
        let (port_a, accept_a) =
            spawn_server_advertising(&format!("{name}-a"), Version::Draft23, 8);
        let (port_b, accept_b) = spawn_server(&format!("{name}-b"), to);
        let client = native_client_with_config(ClientConfig {
            versions: if to == Version::Draft23 {
                vec![to]
            } else {
                vec![Version::Draft23, to]
            },
            ..following_go_away()
        });
        let client = within(async {
            client
                .connect(&format!("moqt://127.0.0.1:{port_a}"))
                .await?
                .await
        })
        .await
        .unwrap();
        let server_a = accept_a.await.unwrap();
        let subscriber = client.subscriber();
        let filter = RangeFilter::new(0, FilterTarget::TrackProperty(0x06), vec![0..=1]).unwrap();
        let filtered = SubscribeTracksOption {
            range_filters: RangeFilters::new(vec![filter]).unwrap(),
            ..SubscribeTracksOption::default()
        };
        let mut request_ids = Vec::new();
        for (namespace, option) in [
            ("filtered", filtered),
            ("plain", SubscribeTracksOption::default()),
        ] {
            let (subscribed, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe_tracks(TrackNamespace::from([namespace]), option),
                    async {
                        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await
                        else {
                            panic!("expected SUBSCRIBE_TRACKS");
                        };
                        handler.ok().await.unwrap();
                    }
                )
            })
            .await;
            request_ids.push(subscribed.unwrap());
        }

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let SessionEvent::SubscribeNameSpace(resent) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE_TRACKS on the new connection");
        };
        let resent_prefix = resent.track_namespace_prefix.clone();
        resent.ok().await.unwrap();
        assert!(within(client.moved_past(0)).await);
        let event = next_event(&client).await;

        // Assert: only the plain one moves, and the application learns of the other
        assert_eq!(resent_prefix, TrackNamespace::from(["plain"]));
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PublishDone, got {event:?}");
        };
        assert_eq!(done.request_id(), request_ids[0]);
        assert_eq!(done.status_code(), PublishDoneCode::GoingAway);
    }

    #[tokio::test]
    async fn go_away_drops_a_filtered_subscribe_tracks_the_new_server_allows_no_filter_for() {
        go_away_from_a_subscribe_tracks_with_filters("migration-tracks-limit", Version::Draft23)
            .await;
    }

    #[tokio::test]
    async fn go_away_to_a_draft18_server_drops_a_filtered_subscribe_tracks() {
        go_away_from_a_subscribe_tracks_with_filters("migration-tracks-18", Version::Draft18).await;
    }

    #[derive(Debug, Clone, Copy)]
    enum Update {
        Forward,
        Priority,
        EndBeforeGroup,
        RangeFilters,
    }

    async fn send_update(
        subscriber: &crate::Subscriber,
        subscription: &Subscription,
        update: Update,
    ) -> anyhow::Result<()> {
        match update {
            Update::Forward => subscriber.update_forward(subscription, false).await,
            Update::Priority => subscriber.update_priority(subscription, 7).await,
            Update::EndBeforeGroup => subscriber.end_before_group(subscription, 9).await,
            Update::RangeFilters => {
                let objects = RangeFilter::new(0, FilterTarget::ObjectId, vec![0..=0]).unwrap();
                let change = RangeFilterUpdate::new(vec![RangeFilterChange::Set(objects)]);
                subscriber
                    .update_range_filters(subscription, change.unwrap())
                    .await
            }
        }
    }

    /// An update waiting for its credit: given up there it changes nothing,
    /// and a GOAWAY move does not wait for it.
    async fn an_update_waiting_for_its_credit(update: Update) {
        // Arrange: the subscription's update credit is taken
        let name = format!("migration-credit-{update:?}");
        let (port_a, accept_a) =
            spawn_server_advertising(&format!("{name}-a"), Version::Draft23, 8);
        let (port_b, accept_b) =
            spawn_server_advertising(&format!("{name}-b"), Version::Draft23, 8);
        let client = connect(port_a, Version::Draft23).await;
        let server_a = accept_a.await.unwrap();
        let (subscription, _, _served) = subscribe(&client, &server_a).await;
        let subscriber = client.subscriber();
        let connection = subscriber.session.connection();
        let credit = within(connection.control.admit_update(subscription.request_id()))
            .await
            .unwrap();

        // Act: an update is given up while it waits
        {
            let given_up = send_update(&subscriber, &subscription, update);
            tokio::pin!(given_up);
            assert!(futures::poll!(&mut given_up).is_pending());
        }
        let recorded = subscription.last_update().lock().await.is_some();
        let filters = subscription.last_update().range_filters().clone();

        // Act: the server moves the session while another one waits
        let waiting = send_update(&subscriber, &subscription, update);
        let moving = async {
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let SessionEvent::Subscribe(resubscribe) = next_event(&server_b).await else {
                panic!("expected SUBSCRIBE");
            };
            let resubscribed = (
                resubscribe.forward,
                resubscribe.subscriber_priority,
                resubscribe.filter_type.update_end_group(),
                resubscribe.range_filters.clone(),
            );
            resubscribe.ok(0, ContentExists::False).await.unwrap();
            assert!(within(client.moved_past(0)).await);
            drop(credit);
            let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                panic!("expected REQUEST_UPDATE on the new connection");
            };
            handler.ok(None);
            let SessionEvent::SubscribeUpdate(previous) = next_event(&server_a).await else {
                panic!("expected REQUEST_UPDATE on the previous connection");
            };
            previous.ok(None);
            resubscribed
        };
        let (sent, resubscribed) = within(async { tokio::join!(waiting, moving) }).await;

        // Assert
        assert!(!recorded, "{update:?}");
        assert!(filters.is_empty(), "{update:?}");
        sent.unwrap();
        assert_eq!(
            resubscribed,
            (
                true,
                SubscribeOption::default().subscriber_priority,
                0,
                RangeFilters::default()
            ),
            "{update:?}"
        );
    }

    #[tokio::test]
    async fn a_forward_update_waiting_for_its_credit_changes_nothing_and_holds_no_move() {
        an_update_waiting_for_its_credit(Update::Forward).await;
    }

    #[tokio::test]
    async fn a_priority_update_waiting_for_its_credit_changes_nothing_and_holds_no_move() {
        an_update_waiting_for_its_credit(Update::Priority).await;
    }

    #[tokio::test]
    async fn an_end_before_group_waiting_for_its_credit_changes_nothing_and_holds_no_move() {
        an_update_waiting_for_its_credit(Update::EndBeforeGroup).await;
    }

    #[tokio::test]
    async fn a_filter_update_waiting_for_its_credit_changes_nothing_and_holds_no_move() {
        an_update_waiting_for_its_credit(Update::RangeFilters).await;
    }

    async fn subscribe_tracks_accepted(
        client: &Session,
        server: &Session,
        namespace: &str,
        option: SubscribeTracksOption,
    ) -> u64 {
        let subscriber = client.subscriber();
        let (subscribed, ()) = within(async {
            tokio::join!(
                subscriber.subscribe_tracks(TrackNamespace::from([namespace]), option),
                async {
                    let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
                        panic!("expected SUBSCRIBE_TRACKS");
                    };
                    handler.ok().await.unwrap();
                }
            )
        })
        .await;
        subscribed.unwrap()
    }

    /// The `subscribe_tracks_id` of a PUBLISH of a track in `namespace`.
    async fn subscribe_tracks_id_of_a_publish(
        client: &Session,
        server: &Session,
        namespace: &str,
    ) -> Option<u64> {
        let publisher = server.publisher();
        let namespace = TrackNamespace::from([namespace]);
        let publishing = tokio::spawn(async move {
            publisher
                .publish(namespace, "track".into(), PublishOption::default())
                .await
        });
        let SessionEvent::Publish(handler) = next_event(client).await else {
            panic!("expected PUBLISH");
        };
        let id = handler.subscribe_tracks_id;
        drop(handler);
        let _ = within(publishing).await;
        id
    }

    /// Makes `from` send GOAWAY naming the server of `port`, and accepts the
    /// SUBSCRIBE_TRACKS sent again there.
    async fn move_tracks(
        client: &Session,
        from: &Session,
        next: (u16, tokio::task::JoinHandle<Session>),
        resent: usize,
        moves_before: u64,
    ) -> Session {
        let (port, accept) = next;
        from.go_away(format!("moqt://127.0.0.1:{port}"))
            .await
            .unwrap();
        let to = accept.await.unwrap();
        for _ in 0..resent {
            let SessionEvent::SubscribeNameSpace(handler) = next_event(&to).await else {
                panic!("expected SUBSCRIBE_TRACKS on the new connection");
            };
            handler.ok().await.unwrap();
        }
        assert!(within(client.moved_past(moves_before)).await);
        to
    }

    #[tokio::test]
    async fn a_subscribe_tracks_keeps_the_id_it_returned_across_moves() {
        // Arrange: the third server allows no Range Filter
        let server = |name: &str, limit| {
            spawn_server_advertising(
                &format!("migration-tracks-id-{name}"),
                Version::Draft23,
                limit,
            )
        };
        let (port_a, accept_a) = server("a", 8);
        let client = connect(port_a, Version::Draft23).await;
        let server_a = accept_a.await.unwrap();
        let plain = subscribe_tracks_accepted(
            &client,
            &server_a,
            "before",
            SubscribeTracksOption::default(),
        )
        .await;
        let before = subscribe_tracks_id_of_a_publish(&client, &server_a, "before").await;
        let server_b = move_tracks(&client, &server_a, server("b", 8), 1, 0).await;
        let filter = RangeFilter::new(0, FilterTarget::TrackProperty(0x06), vec![0..=1]).unwrap();
        let filtered = subscribe_tracks_accepted(
            &client,
            &server_b,
            "after",
            SubscribeTracksOption {
                range_filters: RangeFilters::new(vec![filter]).unwrap(),
                ..SubscribeTracksOption::default()
            },
        )
        .await;

        // Act
        let moved_once = [
            subscribe_tracks_id_of_a_publish(&client, &server_b, "before").await,
            subscribe_tracks_id_of_a_publish(&client, &server_b, "after").await,
        ];
        let server_c = move_tracks(&client, &server_b, server("c", 0), 1, 1).await;
        let SessionEvent::PublishDone(done) = next_event(&client).await else {
            panic!("expected PublishDone");
        };
        let moved_twice = subscribe_tracks_id_of_a_publish(&client, &server_c, "before").await;

        // Assert
        assert_eq!(before, Some(plain));
        assert_eq!(moved_once, [Some(plain), Some(filtered)]);
        assert_eq!(done.request_id(), filtered);
        assert_eq!(moved_twice, Some(plain));
    }

    #[tokio::test]
    async fn go_away_moves_a_subscription_to_the_named_server_at_a_group_boundary() {
        for version in DRAFTS {
            assert_moves_a_subscription_at_a_group_boundary(
                "session-migration",
                Hop::within(version),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn go_away_from_a_draft18_server_moves_a_subscription_to_a_draft14_server() {
        assert_moves_a_subscription_at_a_group_boundary(
            "session-migration-18-14",
            DRAFT18_TO_DRAFT14,
        )
        .await;
    }

    #[tokio::test]
    async fn go_away_from_a_draft14_server_moves_a_subscription_to_a_draft18_server() {
        assert_moves_a_subscription_at_a_group_boundary(
            "session-migration-14-18",
            DRAFT14_TO_DRAFT18,
        )
        .await;
    }

    #[tokio::test]
    async fn a_subscription_moved_to_a_draft18_server_takes_a_datagram_after_a_subgroup() {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect("migration-mixed-14-18", DRAFT14_TO_DRAFT18).await;
        let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        let mut receiver = data_receiver(&client, &subscription).await;
        next_subgroup(&mut receiver).await;
        let server_b = server_b.named_by(&server_a).await;
        let (_, _, served_b) = serve_subscribe(&server_b).await;
        let mut object = datagram_object();
        object.location.group_id = 2;

        // Act
        server_b
            .publisher()
            .create_datagram(&served_b)
            .send_object(&object)
            .await
            .unwrap();
        let received = within(receiver.next()).await;

        // Assert: draft-18 §11 lets a track mix subgroup streams and datagrams, which draft-14 §10 forbids
        assert!(
            matches!(&received, Ok(Some(TrackData::Datagram(datagram))) if datagram.location.group_id == 2),
            "got {received:?}"
        );
    }

    #[tokio::test]
    async fn a_subscription_moved_to_a_draft14_server_takes_a_subgroup_after_a_datagram() {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect("migration-mixed-18-14", DRAFT18_TO_DRAFT14).await;
        let (subscription, _, served_a) = subscribe(&client, &server_a).await;
        let mut object = datagram_object();
        object.location.group_id = 1;
        server_a
            .publisher()
            .create_datagram(&served_a)
            .send_object(&object)
            .await
            .unwrap();
        let mut receiver = data_receiver(&client, &subscription).await;
        next_datagram(&mut receiver).await;
        let server_b = server_b.named_by(&server_a).await;
        let (sender_b, _, _) = serve_subscribe(&server_b).await;

        // Act
        let mut group_2_b = open_subgroup(&sender_b, 2).await;
        send_payload(&mut group_2_b, b"b2-0").await;
        let received = within(receiver.next()).await;

        // Assert: draft-14 §10 forbids the mix only within a draft-14 connection
        assert!(
            matches!(&received, Ok(Some(TrackData::Subgroup(stream))) if stream.group_id() == 2),
            "got {received:?}"
        );
    }

    #[tokio::test]
    async fn go_away_moves_an_absolute_range_from_the_cutover_group_to_its_end_group() {
        // Arrange
        let (port_a, accept_a) = spawn_native_server("session-migration-range-a");
        let (port_b, accept_b) = spawn_native_server("session-migration-range-b");
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        let (subscription, sender_a, _) =
            subscribe_with(&client, &server_a, absolute_range(1, 3)).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let (_, filter_b, _) = serve_subscribe(&server_b).await;

        // Assert: B starts after the group A delivered and keeps the End Group
        assert_eq!(
            filter_b,
            FilterType::AbsoluteRange {
                location: location(2, 0),
                end_group: 3
            }
        );
    }

    #[tokio::test]
    async fn go_away_keeps_the_end_group_a_subscribe_update_narrowed_to() {
        // Arrange
        let (port_a, accept_a) = spawn_native_server("session-migration-update-a");
        let (port_b, accept_b) = spawn_native_server("session-migration-update-b");
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
        client
            .subscriber()
            .end_before_group(&subscription, 4)
            .await
            .unwrap();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let (_, filter_b, _) = serve_subscribe(&server_b).await;

        // Assert: B starts after the group A delivered and ends at the updated End Group
        assert_eq!(
            filter_b,
            FilterType::AbsoluteRange {
                location: location(2, 0),
                end_group: 3
            }
        );
    }

    #[tokio::test]
    async fn an_absolute_range_whose_end_group_arrives_on_the_old_server_stays_there() {
        // Arrange
        let (port_a, accept_a) = spawn_native_server("session-migration-range-end-a");
        let (port_b, accept_b) = spawn_native_server("session-migration-range-end-b");
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        let (subscription, sender_a, _) =
            subscribe_with(&client, &server_a, absolute_range(1, 1)).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let subscribe_on_b = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
        send_payload(&mut group_1_a, b"a1-1").await;
        let previous_tail = next_payload(&mut reader).await;
        group_1_a.sender.close().await.unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;

        // Assert: B gets no SUBSCRIBE; A delivers the rest of the End Group, then closes
        assert!(subscribe_on_b.is_err(), "{subscribe_on_b:?}");
        assert_eq!(previous_tail, payload(1, b"a1-1"));
        assert_eq!(close.expect("A closed once group 1 ended").code, Some(0));
    }

    #[tokio::test]
    async fn a_subscription_with_no_group_arriving_lets_the_old_server_go_at_once() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-quiet-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-quiet-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            group_1_a.sender.close().await.unwrap();
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

            // Act
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let (sender_b, _, _) = serve_subscribe(&server_b).await;
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;
            let mut group_1_b = open_subgroup(&sender_b, 1).await;
            send_payload(&mut group_1_b, b"b1-0").await;
            let mut group_2_b = open_subgroup(&sender_b, 2).await;
            send_payload(&mut group_2_b, b"b2-0").await;
            let after_cutover = next_payload(&mut reader).await;

            // Assert: A closes well before CUTOVER_LIMIT, and B's group 1, which A delivered, is dropped
            assert_eq!(close.expect("A closed at once").code, Some(0));
            assert_eq!(after_cutover, payload(2, b"b2-0"));
        }
    }

    #[tokio::test]
    async fn the_old_server_is_kept_until_the_group_arriving_there_ends() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-open-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-open-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

            // Act
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let _ = serve_subscribe(&server_b).await;
            let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.closed()).await;
            send_payload(&mut group_1_a, b"a1-1").await;
            group_1_a.sender.close().await.unwrap();
            let previous_tail = next_payload(&mut reader).await;
            let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;

            // Assert: A stays open while its group is open, then closes once it ends, well before CUTOVER_LIMIT
            assert!(
                still_open.is_err(),
                "A must stay open while group 1 arrives"
            );
            assert_eq!(previous_tail, payload(1, b"a1-1"));
            assert_eq!(close.expect("A closed once group 1 ended").code, Some(0));
        }
    }

    #[tokio::test]
    async fn the_old_server_is_kept_past_the_grace_period_while_its_group_still_arrives() {
        for version in DRAFTS {
            // Arrange: group 1 stays open on A, and B delivers no group
            let (port_a, accept_a) = spawn_server("session-migration-past-grace-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-past-grace-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let _ = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(0)).await);

            // Act
            let still_open =
                tokio::time::timeout(PREVIOUS_CONNECTION_GRACE * 2, server_a.closed()).await;
            send_payload(&mut group_1_a, b"a1-1").await;
            let previous_tail = next_payload(&mut reader).await;

            // Assert: the track has neither cut over to B nor gone idle on A
            assert!(
                still_open.is_err(),
                "A closed while group 1 still arrived: {version:?}"
            );
            assert_eq!(previous_tail, payload(1, b"a1-1"), "{version:?}");
        }
    }

    #[tokio::test]
    async fn the_old_server_is_kept_for_a_group_that_starts_after_its_track_was_idle() {
        for version in DRAFTS {
            // Arrange: audio keeps A open while the video is between groups
            let (port_a, accept_a) = spawn_server("session-migration-gap-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-gap-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (video, video_a, _) = subscribe(&client, &server_a).await;
            let mut subscriber = client.subscriber();
            let (audio, (audio_a, _, _)) = tokio::join!(
                subscriber.subscribe(
                    TrackNamespace::from(["ns"]),
                    "audio".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe(&server_a)
            );
            let mut video_reader = subscribed_track_reader(&client, &video).await;
            let mut audio_reader = subscribed_track_reader(&client, &audio.unwrap()).await;
            let mut audio_1 = open_subgroup(&audio_a, 1).await;
            send_payload(&mut audio_1, b"audio").await;
            assert_eq!(next_payload(&mut audio_reader).await, payload(1, b"audio"));
            let mut video_1 = open_subgroup(&video_a, 1).await;
            send_payload(&mut video_1, b"v1").await;
            video_1.sender.close().await.unwrap();
            assert_eq!(next_payload(&mut video_reader).await, payload(1, b"v1"));
            let generation = client.connection_generation();
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let _ = serve_subscribe(&server_b).await;
            let _ = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(generation)).await);
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act: the next video group starts on A, then the audio group ends
            let mut video_2 = open_subgroup(&video_a, 2).await;
            send_payload(&mut video_2, b"v2-0").await;
            assert_eq!(next_payload(&mut video_reader).await, payload(2, b"v2-0"));
            audio_1.sender.close().await.unwrap();
            let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.closed()).await;

            // Assert
            assert!(
                still_open.is_err(),
                "A must stay open while video group 2 arrives: {version:?}"
            );
        }
    }

    #[tokio::test]
    async fn groups_the_cutover_refuses_do_not_keep_the_old_server_open() {
        for version in DRAFTS {
            // Arrange: B delivers group 2, so A's later groups are refused
            let (port_a, accept_a) = spawn_server("session-migration-refused-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-refused-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1").await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1"));
            let generation = client.connection_generation();
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let (sender_b, _, _) = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(generation)).await);
            let mut group_2_b = open_subgroup(&sender_b, 2).await;
            send_payload(&mut group_2_b, b"b2").await;
            assert_eq!(next_payload(&mut reader).await, payload(2, b"b2"));

            // Act: A goes on opening groups more often than the quiet period
            group_1_a.sender.close().await.unwrap();
            let group_1_ended = tokio::time::Instant::now();
            let keep_publishing = async {
                for group_id in 2..100 {
                    let mut refused = try_open_subgroup(&sender_a, group_id).await?;
                    try_send_payload(&mut refused, b"a").await?;
                    tokio::time::sleep(PREVIOUS_CONNECTION_QUIET / 4).await;
                }
                anyhow::Ok(())
            };
            tokio::select! {
                _ = server_a.closed() => {}
                published = keep_publishing => {
                    assert!(published.is_err(), "A stayed open for 98 groups: {version:?}");
                    within(server_a.closed()).await;
                }
            }

            // Assert
            assert!(
                group_1_ended.elapsed() < PREVIOUS_CONNECTION_GRACE / 2,
                "A closed only at the grace limit: {version:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_old_server_is_kept_for_a_group_that_starts_after_a_short_gap() {
        for version in DRAFTS {
            // Arrange: one track's group 1 stays open across the move
            let (port_a, accept_a) = spawn_server("session-migration-short-gap-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-short-gap-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

            // Act: group 1 ends after the move, group 2 starts on A 50 ms later,
            // and B never delivers group 2 and delivers group 3 instead
            let generation = client.connection_generation();
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let (sender_b, _, _) = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(generation)).await);
            group_1_a.sender.close().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut group_2_a = open_subgroup(&sender_a, 2).await;
            send_payload(&mut group_2_a, b"a2-0").await;
            let group_2 = next_payload(&mut reader).await;
            let mut group_3_b = open_subgroup(&sender_b, 3).await;
            send_payload(&mut group_3_b, b"b3-0").await;
            let group_3 = next_payload(&mut reader).await;

            // Assert: the gap does not close A before group 2 starts there
            assert_eq!(group_2, payload(2, b"a2-0"), "{version:?}");
            assert_eq!(group_3, payload(3, b"b3-0"), "{version:?}");
        }
    }

    #[tokio::test]
    async fn the_old_server_is_kept_for_the_groups_before_the_new_servers_start() {
        for version in DRAFTS {
            // Arrange: group 1 has ended on A; B already holds group 2, so its
            // SUBSCRIBE starts at group 3 and group 2 can only come from A
            let (port_a, accept_a) = spawn_server("session-migration-owed-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-owed-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            group_1_a.sender.close().await.unwrap();
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));

            // Act
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let largest_on_b = ContentExists::True {
                location: location(2, 0),
            };
            let (sender_b, _, _) = serve_subscribe_with_content(&server_b, largest_on_b).await;
            let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.closed()).await;
            let mut group_2_a = open_subgroup(&sender_a, 2).await;
            send_payload(&mut group_2_a, b"a2-0").await;
            group_2_a.sender.close().await.unwrap();
            let owed = next_payload(&mut reader).await;
            let mut group_3_b = open_subgroup(&sender_b, 3).await;
            send_payload(&mut group_3_b, b"b3-0").await;
            let after_cutover = next_payload(&mut reader).await;

            // Assert: no group is skipped between the connections
            assert!(
                still_open.is_err(),
                "A must stay open while it owes group 2: {version:?}"
            );
            assert_eq!(owed, payload(2, b"a2-0"), "{version:?}");
            assert_eq!(after_cutover, payload(3, b"b3-0"), "{version:?}");
        }
    }

    #[tokio::test]
    async fn publish_done_keeps_the_ids_the_application_knows_and_drops_the_drained_one() {
        for version in DRAFTS {
            // Arrange: a group still arriving on A keeps A open after the migration
            let (port_a, accept_a) = spawn_server("session-migration-done-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-done-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, served_a) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let (_, _, served_b) = serve_subscribe(&server_b).await;
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            server_a
                .publisher()
                .publish_done(&served_a, PublishDoneCode::GoingAway, 0, String::new())
                .await
                .unwrap();
            server_b
                .publisher()
                .publish_done(&served_b, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let event = next_event(&client).await;
            let ended = within(subscription.done()).await;

            // Assert: only B's PUBLISH_DONE arrives, under the first request id, and ends the subscription
            let SessionEvent::PublishDone(done) = event else {
                panic!("expected PUBLISH_DONE, got {event:?}");
            };
            assert_eq!(done.request_id(), subscription.request_id());
            assert_eq!(done.status_code(), PublishDoneCode::TrackEnded);
            assert_eq!(
                ended.map(|ended| ended.status_code()),
                Some(PublishDoneCode::TrackEnded)
            );
        }
    }

    #[tokio::test]
    async fn go_away_does_not_subscribe_again_to_a_track_publish_done_ended() {
        for version in DRAFTS {
            // Arrange: a Stream Count of 0 keeps the sink for the grace period
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-publish-done-ended", Hop::within(version)).await;
            let (subscription, _, served_a) = subscribe(&client, &server_a).await;
            server_a
                .publisher()
                .publish_done(&served_a, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let event = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.receive_event()).await;
            assert!(
                matches!(event, Ok(Ok(SessionEvent::PublishDone(_)))),
                "{event:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            let server_b = server_b.named_by(&server_a).await;
            let subscribe_seen =
                tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
            let still_carried = client
                .context()
                .read_carried()
                .await
                .unwrap()
                .update(|carried| {
                    carried
                        .subscriptions
                        .contains_key(&LogicalId::new(subscription.request_id()))
                });

            // Assert
            assert!(subscribe_seen.is_err(), "{subscribe_seen:?}");
            assert!(!still_carried);
        }
    }

    async fn assert_subscribes_the_namespaces_again(name: &str, hop: Hop) {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(name, hop).await;
        let subscriber = client.subscriber();
        let (subscribed, ()) = tokio::join!(
            subscriber.subscribe_namespace(
                TrackNamespace::from(["room"]),
                NamespaceInterest::Namespaces
            ),
            async {
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await else {
                    panic!("expected SUBSCRIBE_NAMESPACE");
                };
                handler.ok().await.unwrap();
            }
        );
        subscribed.unwrap();

        // Act
        let server_b = server_b.named_by(&server_a).await;
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE_NAMESPACE on the new connection");
        };
        handler.ok().await.unwrap();
        let _pending = server_b
            .publisher()
            .begin_publish_namespace(TrackNamespace::from(["room", "alice"]))
            .await
            .unwrap();
        let event = next_event(&client).await;

        // Assert: the GOAWAY itself is not returned
        assert_eq!(
            handler.track_namespace_prefix,
            TrackNamespace::from(["room"])
        );
        let SessionEvent::PublishNamespace(announced) = event else {
            panic!("expected PUBLISH_NAMESPACE, got {event:?}");
        };
        assert_eq!(
            announced.track_namespace,
            TrackNamespace::from(["room", "alice"])
        );
    }

    #[tokio::test]
    async fn go_away_subscribes_the_namespaces_again_and_forwards_the_new_events() {
        for version in DRAFTS {
            assert_subscribes_the_namespaces_again(
                "session-migration-namespace",
                Hop::within(version),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn go_away_from_a_draft18_server_subscribes_the_namespaces_again_on_a_draft14_server() {
        assert_subscribes_the_namespaces_again(
            "session-migration-namespace-18-14",
            DRAFT18_TO_DRAFT14,
        )
        .await;
    }

    #[tokio::test]
    async fn go_away_from_a_draft14_server_subscribes_the_namespaces_again_on_a_draft18_server() {
        assert_subscribes_the_namespaces_again(
            "session-migration-namespace-14-18",
            DRAFT14_TO_DRAFT18,
        )
        .await;
    }

    #[tokio::test]
    async fn go_away_sends_subscribe_tracks_again_with_its_option() {
        // Arrange
        let (port_a, accept_a) = spawn_server("session-migration-tracks-a", Version::Draft18);
        let (port_b, accept_b) = spawn_server("session-migration-tracks-b", Version::Draft18);
        let client = connect(port_a, Version::Draft18).await;
        let server_a = accept_a.await.unwrap();
        let subscriber = client.subscriber();
        let option = SubscribeTracksOption {
            forward: false,
            ..SubscribeTracksOption::default()
        };
        let (subscribed, ()) = tokio::join!(
            subscriber.subscribe_tracks(TrackNamespace::from(["room"]), option),
            async {
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await else {
                    panic!("expected SUBSCRIBE_TRACKS");
                };
                handler.ok().await.unwrap();
            }
        );
        subscribed.unwrap();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let event = next_event(&server_b).await;

        // Assert
        let SessionEvent::SubscribeNameSpace(handler) = event else {
            panic!("expected SUBSCRIBE_TRACKS on the new connection, got {event:?}");
        };
        assert!(!handler.forward);
    }

    #[tokio::test]
    async fn go_away_sends_each_draft23_subscribe_tracks_of_a_namespace_with_its_own_option() {
        // Arrange: draft-23 lets two SUBSCRIBE_TRACKS of a prefix overlap
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-overlapping-tracks",
            Hop::within(Version::Draft23),
        )
        .await;
        let subscriber = client.subscriber();
        for forward in [false, true] {
            let option = SubscribeTracksOption {
                forward,
                ..SubscribeTracksOption::default()
            };
            let (subscribed, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe_tracks(TrackNamespace::from(["room"]), option),
                    async {
                        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await
                        else {
                            panic!("expected SUBSCRIBE_TRACKS");
                        };
                        handler.ok().await.unwrap();
                    }
                )
            })
            .await;
            subscribed.unwrap();
        }

        // Act
        let server_b = server_b.named_by(&server_a).await;
        let mut forwards = Vec::new();
        for _ in 0..2 {
            let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_b).await else {
                panic!("expected SUBSCRIBE_TRACKS on the new connection");
            };
            forwards.push(handler.forward);
            handler.ok().await.unwrap();
        }
        assert!(within(client.moved_past(0)).await);

        // Assert
        forwards.sort_unstable();
        assert_eq!(forwards, [false, true]);
    }

    #[tokio::test]
    async fn unsubscribe_namespace_withdraws_each_draft23_subscribe_tracks_of_a_namespace() {
        // Arrange: draft-23 lets two SUBSCRIBE_TRACKS of a prefix overlap
        let Migration {
            client, server_a, ..
        } = Migration::connect(
            "overlapping-tracks-withdrawn",
            Hop::within(Version::Draft23),
        )
        .await;
        let subscriber = client.subscriber();
        for _ in 0..2 {
            let (subscribed, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe_tracks(
                        TrackNamespace::from(["room"]),
                        SubscribeTracksOption::default()
                    ),
                    async {
                        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await
                        else {
                            panic!("expected SUBSCRIBE_TRACKS");
                        };
                        handler.ok().await.unwrap();
                    }
                )
            })
            .await;
            subscribed.unwrap();
        }

        // Act
        within(subscriber.unsubscribe_namespace(TrackNamespace::from(["room"])))
            .await
            .unwrap();

        // Assert
        for _ in 0..2 {
            let event = next_event(&server_a).await;
            assert!(
                matches!(event, SessionEvent::UnsubscribeNamespace(_)),
                "{event:?}"
            );
        }
    }

    #[tokio::test]
    async fn go_away_sends_one_subscribe_tracks_for_two_identical_ones() {
        // Arrange: draft-23
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect("migration-identical-tracks", Hop::within(Version::Draft23)).await;
        for _ in 0..2 {
            subscribe_tracks_accepted(&client, &server_a, "room", SubscribeTracksOption::default())
                .await;
        }

        // Act
        let server_b = server_b.named_by(&server_a).await;
        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE_TRACKS on the new connection");
        };
        handler.ok().await.unwrap();
        assert!(within(client.moved_past(0)).await);
        let after = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;

        // Assert: one request stands for both
        assert!(after.is_err(), "B got {after:?}");
    }

    #[tokio::test]
    async fn an_update_waiting_for_the_credit_of_a_connection_the_move_closed_goes_to_the_new_one()
    {
        // Arrange: the update credit of A is taken
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-update-closed-credit",
            Hop::within(Version::Draft23),
        )
        .await;
        let (subscription, _sender, _served) = subscribe(&client, &server_a).await;
        let previous = client.context().connection();
        let credit = within(previous.control.admit_update(subscription.request_id()))
            .await
            .unwrap();
        let subscriber = client.subscriber();
        let mut updating = std::pin::pin!(subscriber.update_forward(&subscription, false));
        assert!(futures::poll!(&mut updating).is_pending());

        // Act: the move ends and A is gone before the update goes on
        let server_b = server_b.named_by(&server_a).await;
        let _resubscribed = serve_subscribe(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        previous.close(TerminationErrorCode::NoError, "");
        within(async {
            while client.context().live_connections().len() > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(credit);
        let answering = async {
            let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                panic!("expected REQUEST_UPDATE on the new connection");
            };
            handler.ok(None);
        };
        let (updated, ()) = within(async { tokio::join!(updating, answering) }).await;

        // Assert
        updated.unwrap();
    }

    #[tokio::test]
    async fn go_away_subscribes_each_namespace_interest_again() {
        // Arrange
        let (port_a, accept_a) = spawn_server("session-migration-interest-a", Version::Draft18);
        let (port_b, accept_b) = spawn_server("session-migration-interest-b", Version::Draft18);
        let client = connect(port_a, Version::Draft18).await;
        let server_a = accept_a.await.unwrap();
        let subscriber = client.subscriber();
        let (subscribed, ()) = tokio::join!(
            subscriber
                .subscribe_namespace(TrackNamespace::from(["room"]), NamespaceInterest::Tracks),
            async {
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await else {
                    panic!("expected SUBSCRIBE_TRACKS");
                };
                handler.ok().await.unwrap();
            }
        );
        subscribed.unwrap();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let event = next_event(&server_b).await;

        // Assert
        let SessionEvent::SubscribeNameSpace(handler) = event else {
            panic!("expected SUBSCRIBE_TRACKS on the new connection, got {event:?}");
        };
        assert_eq!(handler.interest, NamespaceInterest::Tracks);
        assert_eq!(
            handler.track_namespace_prefix,
            TrackNamespace::from(["room"])
        );
    }

    async fn next_subscribe(client: &Session) -> SubscribeHandler {
        loop {
            match next_event(client).await {
                SessionEvent::Subscribe(handler) => return handler,
                SessionEvent::Unsubscribe(_) => {}
                event => panic!("expected SUBSCRIBE, got {event:?}"),
            }
        }
    }

    #[tokio::test]
    async fn go_away_does_not_subscribe_again_to_an_unsubscribed_namespace() {
        // Arrange: "room" is subscribed before "lobby", so a renewed "room" would reach server B first
        let (port_a, accept_a) = spawn_native_server("session-migration-unsubscribed-a");
        let (port_b, accept_b) = spawn_native_server("session-migration-unsubscribed-b");
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        subscribe_namespace_accepted(
            &client,
            &server_a,
            &["room"],
            NamespaceInterest::NamespacesAndTracks,
        )
        .await;
        subscribe_namespace_accepted(
            &client,
            &server_a,
            &["lobby"],
            NamespaceInterest::NamespacesAndTracks,
        )
        .await;
        client
            .subscriber()
            .unsubscribe_namespace(TrackNamespace::from(["room"]))
            .await
            .unwrap();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let event = next_event(&server_b).await;

        // Assert
        let SessionEvent::SubscribeNameSpace(handler) = event else {
            panic!("expected SUBSCRIBE_NAMESPACE on the new connection, got {event:?}");
        };
        assert_eq!(
            handler.track_namespace_prefix,
            TrackNamespace::from(["lobby"])
        );
    }

    #[tokio::test]
    async fn a_namespace_the_old_server_refuses_during_go_away_is_withdrawn_from_the_new_one() {
        for version in DRAFTS {
            // Arrange: the migration holds the carried lock while it announces the unanswered "room" on B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-refused-namespace", Hop::within(version))
                .await;
            let pending = within(
                client
                    .publisher()
                    .begin_publish_namespace(TrackNamespace::from(["room"])),
            )
            .await
            .unwrap();
            let SessionEvent::PublishNamespace(refused) = next_event(&server_a).await else {
                panic!("expected PUBLISH_NAMESPACE on A");
            };
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::PublishNamespace(announced) = next_event(&server_b).await else {
                panic!("expected PUBLISH_NAMESPACE on B");
            };

            // Act: A refuses while the migration waits for B, then B accepts
            let accepted = tokio::spawn(pending.accepted());
            refused
                .error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();
            within(async {
                while client.publishes_namespace(&TrackNamespace::from(["room"])) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            announced.ok().await.unwrap();
            let accepted = within(accepted).await.unwrap();
            let event = next_event(&server_b).await;

            // Assert
            assert!(
                matches!(accepted, Err(RequestFailure::Rejected { .. })),
                "{version:?}: {accepted:?}"
            );
            let SessionEvent::PublishNamespaceDone(done) = event else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE on B, got {event:?}");
            };
            assert_eq!(done.track_namespace, TrackNamespace::from(["room"]));
        }
    }

    #[tokio::test]
    async fn a_subscribe_namespace_the_old_server_refuses_during_go_away_is_withdrawn_from_the_new_one()
     {
        for version in DRAFTS {
            // Arrange: the migration holds the carried lock while it re-sends the unanswered "room" on B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-refused-subscribe-namespace",
                Hop::within(version),
            )
            .await;
            let subscriber = client.subscriber();
            let subscribed = tokio::spawn(async move {
                subscriber
                    .subscribe_namespace(
                        TrackNamespace::from(["room"]),
                        NamespaceInterest::Namespaces,
                    )
                    .await
            });
            let SessionEvent::SubscribeNameSpace(refused) = next_event(&server_a).await else {
                panic!("{version:?}: expected SUBSCRIBE_NAMESPACE on A");
            };
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::SubscribeNameSpace(accepted) = next_event(&server_b).await else {
                panic!("{version:?}: expected SUBSCRIBE_NAMESPACE on B");
            };

            // Act: A refuses while the migration waits for B, then B accepts
            refused
                .error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();
            accepted.ok().await.unwrap();
            let subscribed = within(subscribed).await.unwrap();
            let event = next_event(&server_b).await;

            // Assert: the caller sees the refusal and the new server's subscription is withdrawn
            assert!(
                matches!(subscribed, Err(RequestFailure::Rejected { .. })),
                "{version:?}: {subscribed:?}"
            );
            let SessionEvent::UnsubscribeNamespace(withdrawn) = event else {
                panic!("{version:?}: expected UNSUBSCRIBE_NAMESPACE on B, got {event:?}");
            };
            assert_eq!(
                withdrawn.track_namespace_prefix,
                TrackNamespace::from(["room"]),
                "{version:?}"
            );
            if version != Version::Draft14 {
                let announced = server_b
                    .publisher()
                    .begin_publish_subscribed_namespace(TrackNamespace::from(["room", "alice"]))
                    .await;

                // Assert: B has no subscription left to announce to
                assert!(
                    matches!(announced, Err(RequestFailure::NoNamespaceSubscription)),
                    "{version:?}: B still announced to a withdrawn subscription"
                );
            }
        }
    }

    #[tokio::test]
    async fn rejecting_one_of_two_subscriptions_to_the_same_prefix_keeps_the_new_subscription() {
        for version in DRAFTS {
            // Arrange: two logical subscriptions share prefix and interest, re-sent as one request on B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-refused-shared-subscribe-namespace",
                Hop::within(version),
            )
            .await;
            let first = tokio::spawn({
                let subscriber = client.subscriber();
                async move {
                    subscriber
                        .subscribe_namespace(
                            TrackNamespace::from(["room"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await
                }
            });
            let second = tokio::spawn({
                let subscriber = client.subscriber();
                async move {
                    subscriber
                        .subscribe_namespace(
                            TrackNamespace::from(["room"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await
                }
            });
            let SessionEvent::SubscribeNameSpace(refused) = next_event(&server_a).await else {
                panic!("{version:?}: expected first SUBSCRIBE_NAMESPACE on A");
            };
            let SessionEvent::SubscribeNameSpace(other) = next_event(&server_a).await else {
                panic!("{version:?}: expected second SUBSCRIBE_NAMESPACE on A");
            };
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::SubscribeNameSpace(accepted) = next_event(&server_b).await else {
                panic!("{version:?}: expected SUBSCRIBE_NAMESPACE on B");
            };

            // Act: A refuses one while the migration waits for B, then B accepts and A accepts the other
            refused
                .error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();
            accepted.ok().await.unwrap();
            other.ok().await.unwrap();
            let results = [within(first).await.unwrap(), within(second).await.unwrap()];
            let withdrawn = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;

            // Assert: the shared subscription on B stays, so B receives no UNSUBSCRIBE_NAMESPACE
            assert!(
                results
                    .iter()
                    .any(|result| matches!(result, Err(RequestFailure::Rejected { .. }))),
                "{version:?}: {results:?}"
            );
            assert!(
                results.iter().filter(|result| result.is_ok()).count() == 1,
                "{version:?}: {results:?}"
            );
            assert!(withdrawn.is_err(), "{version:?}: B got {withdrawn:?}");
        }
    }

    #[tokio::test]
    async fn a_subscribe_namespace_rejected_on_the_current_connection_withdraws_the_migrated_one() {
        for version in DRAFTS {
            // Arrange: S0 is migrated to B, then S1 of the same prefix and interest is sent on B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-refused-current-subscribe-namespace",
                Hop::within(version),
            )
            .await;
            let s0 = tokio::spawn({
                let subscriber = client.subscriber();
                async move {
                    subscriber
                        .subscribe_namespace(
                            TrackNamespace::from(["room"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await
                }
            });
            let SessionEvent::SubscribeNameSpace(s0_a) = next_event(&server_a).await else {
                panic!("{version:?}: expected S0 SUBSCRIBE_NAMESPACE on A");
            };
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::SubscribeNameSpace(s0_b) = next_event(&server_b).await else {
                panic!("{version:?}: expected S0 SUBSCRIBE_NAMESPACE on B");
            };
            s0_b.ok().await.unwrap();
            within(client.moved_past(0)).await;
            let s1 = tokio::spawn({
                let subscriber = client.subscriber();
                async move {
                    subscriber
                        .subscribe_namespace(
                            TrackNamespace::from(["room"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await
                }
            });
            let SessionEvent::SubscribeNameSpace(s1_b) = next_event(&server_b).await else {
                panic!("{version:?}: expected S1 SUBSCRIBE_NAMESPACE on B");
            };

            // Act: A rejects S0 while S1's record keeps its subscription, then B rejects S1
            s0_a.error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();
            let s0_result = within(s0).await.unwrap();
            s1_b.error(RequestErrorCode::NamespacePrefixOverlap, "overlap".into())
                .await
                .unwrap();
            let s1_result = within(s1).await.unwrap();
            let event = tokio::time::timeout(NO_EVENT_TIMEOUT, next_event(&server_b))
                .await
                .unwrap_or_else(|_| panic!("{version:?}: S1's rejection withdrew nothing on B"));

            // Assert: both callers see refusal and the migrated subscription on B is withdrawn
            assert!(
                matches!(s0_result, Err(RequestFailure::Rejected { .. })),
                "{version:?}: S0 got {s0_result:?}"
            );
            assert!(
                matches!(s1_result, Err(RequestFailure::Rejected { .. })),
                "{version:?}: S1 got {s1_result:?}"
            );
            let SessionEvent::UnsubscribeNamespace(withdrawn) = event else {
                panic!("{version:?}: expected UNSUBSCRIBE_NAMESPACE on B, got {event:?}");
            };
            assert_eq!(
                withdrawn.track_namespace_prefix,
                TrackNamespace::from(["room"]),
                "{version:?}"
            );
            if version != Version::Draft14 {
                let announced = server_b
                    .publisher()
                    .begin_publish_subscribed_namespace(TrackNamespace::from(["room", "alice"]))
                    .await;

                // Assert: B has no migrated subscription left to announce to
                assert!(
                    matches!(announced, Err(RequestFailure::NoNamespaceSubscription)),
                    "{version:?}: B still announced to a withdrawn subscription"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_subscribe_namespace_rejected_without_a_move_is_withdrawn() {
        for version in DRAFTS {
            // Arrange: a session that follows GOAWAY rejects a carried subscription before any move
            let Migration {
                client, server_a, ..
            } = Migration::connect(
                "session-migration-refused-before-move",
                Hop::within(version),
            )
            .await;
            let subscribed = tokio::spawn({
                let subscriber = client.subscriber();
                async move {
                    subscriber
                        .subscribe_namespace(
                            TrackNamespace::from(["room"]),
                            NamespaceInterest::Namespaces,
                        )
                        .await
                }
            });
            let SessionEvent::SubscribeNameSpace(refused) = next_event(&server_a).await else {
                panic!("{version:?}: expected SUBSCRIBE_NAMESPACE on A");
            };

            // Act: A rejects it, with no migration in progress
            refused
                .error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();
            let result = within(subscribed).await.unwrap();
            let event = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.receive_event()).await;

            // Assert: the caller sees refusal; draft-14 gets the withdrawal by prefix,
            // draft-18 finds no stream left to withdraw
            assert!(
                matches!(result, Err(RequestFailure::Rejected { .. })),
                "{version:?}: {result:?}"
            );
            match version {
                Version::Draft14 => {
                    let Ok(Ok(SessionEvent::UnsubscribeNamespace(withdrawn))) = event else {
                        panic!("{version:?}: expected UNSUBSCRIBE_NAMESPACE on A, got {event:?}");
                    };
                    assert_eq!(
                        withdrawn.track_namespace_prefix,
                        TrackNamespace::from(["room"]),
                        "{version:?}"
                    );
                }
                Version::Draft18 | Version::Draft23 => {
                    assert!(event.is_err(), "{version:?}: A got {event:?}")
                }
            }
        }
    }

    fn spawn_subscribe_room_namespaces_and_tracks(
        client: &Session,
    ) -> tokio::task::JoinHandle<Result<(), RequestFailure>> {
        let subscriber = client.subscriber();
        tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["room"]),
                    NamespaceInterest::NamespacesAndTracks,
                )
                .await
        })
    }

    async fn refuse_the_tracks_half(server: &Session) {
        for _ in 0..2 {
            let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
                panic!("expected SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS");
            };
            if handler.interest == NamespaceInterest::Tracks {
                handler
                    .error(RequestErrorCode::NamespacePrefixOverlap, "overlap".into())
                    .await
                    .unwrap();
            } else {
                handler.ok().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_draft18_namespace_subscription_whose_tracks_half_is_refused_withdraws_only_its_namespaces_half()
     {
        // Arrange: room's tracks are already subscribed on their own
        let Migration {
            client, server_a, ..
        } = Migration::connect(
            "session-namespace-half-refused",
            Hop::within(Version::Draft18),
        )
        .await;
        subscribe_namespace_accepted(&client, &server_a, &["room"], NamespaceInterest::Tracks)
            .await;
        let subscribed = spawn_subscribe_room_namespaces_and_tracks(&client);

        // Act
        refuse_the_tracks_half(&server_a).await;
        let result = within(subscribed).await.unwrap();
        let withdrawn = next_event(&server_a).await;
        let after = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.receive_event()).await;

        // Assert: the earlier tracks subscription stays
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        let SessionEvent::UnsubscribeNamespace(withdrawn) = withdrawn else {
            panic!("expected UNSUBSCRIBE_NAMESPACE on A, got {withdrawn:?}");
        };
        assert_eq!(
            withdrawn.track_namespace_prefix,
            TrackNamespace::from(["room"])
        );
        assert_eq!(withdrawn.interest, NamespaceInterest::Namespaces);
        assert!(after.is_err(), "A got {after:?}");
    }

    #[tokio::test]
    async fn a_refused_namespace_subscription_leaves_other_namespaces_to_subscribe_again_after_go_away()
     {
        // Arrange: other is subscribed for namespaces, then room's tracks half is refused
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "session-namespace-half-refused-carried",
            Hop::within(Version::Draft18),
        )
        .await;
        subscribe_namespace_accepted(
            &client,
            &server_a,
            &["other"],
            NamespaceInterest::Namespaces,
        )
        .await;
        let subscribed = spawn_subscribe_room_namespaces_and_tracks(&client);
        refuse_the_tracks_half(&server_a).await;
        within(subscribed).await.unwrap().unwrap_err();
        let SessionEvent::UnsubscribeNamespace(_) = next_event(&server_a).await else {
            panic!("expected room's namespaces half withdrawn on A");
        };

        // Act
        let server_b = server_b.named_by(&server_a).await;
        let SessionEvent::SubscribeNameSpace(resubscribed) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE_NAMESPACE on B");
        };
        resubscribed.ok().await.unwrap();
        let after = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;

        // Assert
        assert_eq!(
            resubscribed.track_namespace_prefix,
            TrackNamespace::from(["other"])
        );
        assert_eq!(resubscribed.interest, NamespaceInterest::Namespaces);
        assert!(after.is_err(), "B got {after:?}");
    }

    #[tokio::test]
    async fn rejecting_tracks_of_a_draft18_namespace_subscription_keeps_its_namespaces_on_a_draft14_server()
     {
        // Arrange: S1 asks for namespaces and S2 for tracks on draft-18 A; one merged request runs on draft-14 B
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "session-migration-refused-merged-interest",
            DRAFT18_TO_DRAFT14,
        )
        .await;
        let subscriber = client.subscriber();
        let (s1, ()) = tokio::join!(
            subscriber.subscribe_namespace(
                TrackNamespace::from(["room"]),
                NamespaceInterest::Namespaces,
            ),
            async {
                let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await else {
                    panic!("expected S1 SUBSCRIBE_NAMESPACE on A");
                };
                handler.ok().await.unwrap();
            }
        );
        s1.unwrap();
        let s2 = tokio::spawn({
            let subscriber = client.subscriber();
            async move {
                subscriber
                    .subscribe_namespace(TrackNamespace::from(["room"]), NamespaceInterest::Tracks)
                    .await
            }
        });
        let SessionEvent::SubscribeNameSpace(s2_a) = next_event(&server_a).await else {
            panic!("expected S2 SUBSCRIBE_TRACKS on A");
        };
        let _kept = keep_old_connection_live(&server_a, &client).await;
        let server_b = server_b.named_by(&server_a).await;
        let SessionEvent::SubscribeNameSpace(merged_b) = next_event(&server_b).await else {
            panic!("expected merged SUBSCRIBE_NAMESPACE on B");
        };
        merged_b.ok().await.unwrap();
        within(client.moved_past(0)).await;

        // Act: A rejects S2's tracks while S1's namespaces record remains
        s2_a.error(RequestErrorCode::Unauthorized, "not here".into())
            .await
            .unwrap();
        let result = within(s2).await.unwrap();
        let on_b = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;

        // Assert: S2 fails, but B keeps S1's merged subscription and announces through it
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        assert!(on_b.is_err(), "B got {on_b:?}");
        let namespace = TrackNamespace::from(["room", "alice"]);
        announce_namespace(&client, &server_b, &namespace).await;
    }

    #[tokio::test]
    async fn rejecting_an_overlapping_draft14_namespace_subscription_keeps_the_older_one() {
        // Arrange: S1 covers namespaces and tracks on A; S2 asks for namespaces and is pending
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "session-migration-refused-draft14-overlap",
            Hop::within(Version::Draft14),
        )
        .await;
        subscribe_namespace_accepted(
            &client,
            &server_a,
            &["room"],
            NamespaceInterest::NamespacesAndTracks,
        )
        .await;
        let s2 = tokio::spawn({
            let subscriber = client.subscriber();
            async move {
                subscriber
                    .subscribe_namespace(
                        TrackNamespace::from(["room"]),
                        NamespaceInterest::Namespaces,
                    )
                    .await
            }
        });
        let SessionEvent::SubscribeNameSpace(s2_a) = next_event(&server_a).await else {
            panic!("expected S2 SUBSCRIBE_NAMESPACE on A");
        };
        let _kept = keep_old_connection_live(&server_a, &client).await;
        let server_b = server_b.named_by(&server_a).await;
        let SessionEvent::SubscribeNameSpace(merged_b) = next_event(&server_b).await else {
            panic!("expected merged SUBSCRIBE_NAMESPACE on B");
        };
        merged_b.ok().await.unwrap();
        within(client.moved_past(0)).await;

        // Act: A rejects S2 with NAMESPACE_PREFIX_OVERLAP
        s2_a.error(RequestErrorCode::NamespacePrefixOverlap, "overlap".into())
            .await
            .unwrap();
        let result = within(s2).await.unwrap();
        let (on_a, on_b) = tokio::join!(
            tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.receive_event()),
            tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()),
        );

        // Assert: S2 fails and neither connection receives a prefix withdrawal
        assert!(
            matches!(result, Err(RequestFailure::Rejected { .. })),
            "{result:?}"
        );
        assert!(on_a.is_err(), "A got {on_a:?}");
        assert!(on_b.is_err(), "B got {on_b:?}");
        let namespace = TrackNamespace::from(["room", "alice"]);
        announce_namespace(&client, &server_b, &namespace).await;
    }

    /// A change to the server's namespace subscription, as a withdrawal race
    /// test sees it.
    #[derive(Debug, PartialEq)]
    enum NamespaceWire {
        Subscribed,
        Unsubscribed,
    }

    fn spawn_subscribe_room(
        client: &Session,
    ) -> tokio::task::JoinHandle<Result<(), RequestFailure>> {
        let subscriber = client.subscriber();
        tokio::spawn(async move {
            subscriber
                .subscribe_namespace(
                    TrackNamespace::from(["room"]),
                    NamespaceInterest::Namespaces,
                )
                .await
        })
    }

    async fn answer_namespace_change(event: SessionEvent) -> NamespaceWire {
        match event {
            SessionEvent::SubscribeNameSpace(handler) => {
                handler.ok().await.unwrap();
                NamespaceWire::Subscribed
            }
            SessionEvent::UnsubscribeNamespace(_) => NamespaceWire::Unsubscribed,
            event => panic!("expected a namespace subscription change, got {event:?}"),
        }
    }

    /// Subscribes "room" as S1 while `withdrawal` waits before writing its
    /// UNSUBSCRIBE_NAMESPACE, then releases it. S1 reaches `server` and
    /// finishes at once unless the withdrawal keeps it out until its write.
    /// Returns the withdrawal's and S1's results and the changes `server`
    /// saw, answering every SUBSCRIBE_NAMESPACE with OK.
    async fn subscribe_while_withdrawal_waits<T>(
        client: &Session,
        server: &Session,
        withdrawal: tokio::task::JoinHandle<T>,
    ) -> (T, Result<(), RequestFailure>, Vec<NamespaceWire>) {
        let steps = &client.context().namespace_withdraw_steps;
        let withdrawing = within(async {
            loop {
                if let Some((Some(task), _)) = steps.held().first() {
                    break *task;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let mut subscribing = spawn_subscribe_room(client);
        let mut changes = Vec::new();
        let mut subscribed = None;
        if let Ok(event) = tokio::time::timeout(NO_EVENT_TIMEOUT, next_event(server)).await {
            changes.push(answer_namespace_change(event).await);
            subscribed = Some(within(&mut subscribing).await.unwrap());
        }
        steps.release(withdrawing);
        let withdrawn = within(withdrawal).await.unwrap();
        while let Ok(event) = tokio::time::timeout(NO_EVENT_TIMEOUT, next_event(server)).await {
            changes.push(answer_namespace_change(event).await);
        }
        let subscribed = match subscribed {
            Some(subscribed) => subscribed,
            None => within(subscribing).await.unwrap(),
        };
        (withdrawn, subscribed, changes)
    }

    fn withdrawn_after_subscribed(changes: &[NamespaceWire]) -> bool {
        changes
            .iter()
            .skip_while(|change| **change != NamespaceWire::Subscribed)
            .any(|change| *change == NamespaceWire::Unsubscribed)
    }

    #[tokio::test]
    async fn a_namespace_subscription_sent_while_a_rejected_one_is_withdrawn_stays_subscribed() {
        for version in DRAFTS {
            // Arrange: A rejects S0, whose withdrawal stops after deciding to withdraw "room" from A
            let Migration {
                client, server_a, ..
            } = Migration::connect("session-migration-withdraw-race", Hop::within(version)).await;
            client.context().namespace_withdraw_steps.hold();
            let s0 = spawn_subscribe_room(&client);
            let SessionEvent::SubscribeNameSpace(refused) = next_event(&server_a).await else {
                panic!("{version:?}: expected S0 SUBSCRIBE_NAMESPACE on A");
            };
            refused
                .error(RequestErrorCode::Unauthorized, "not here".into())
                .await
                .unwrap();

            // Act: S1 subscribes "room" while the withdrawal waits, then the withdrawal goes on
            let (s0_result, s1_result, changes) =
                subscribe_while_withdrawal_waits(&client, &server_a, s0).await;

            // Assert: S0 fails, S1 succeeds, and A keeps S1's subscription
            assert!(
                matches!(s0_result, Err(RequestFailure::Rejected { .. })),
                "{version:?}: S0 got {s0_result:?}"
            );
            assert!(s1_result.is_ok(), "{version:?}: S1 got {s1_result:?}");
            assert!(
                !withdrawn_after_subscribed(&changes),
                "{version:?}: S0's withdrawal ended S1's subscription on A: {changes:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_namespace_subscription_sent_while_its_prefix_is_unsubscribed_stays_subscribed() {
        // Arrange: draft-14 withdraws by prefix; unsubscribing S0's "room" stops before its write
        let Migration {
            client, server_a, ..
        } = Migration::connect(
            "session-migration-unsubscribe-race",
            Hop::within(Version::Draft14),
        )
        .await;
        subscribe_namespace_accepted(&client, &server_a, &["room"], NamespaceInterest::Namespaces)
            .await;
        client.context().namespace_withdraw_steps.hold();
        let unsubscribing = tokio::spawn({
            let subscriber = client.subscriber();
            async move {
                subscriber
                    .unsubscribe_namespace(TrackNamespace::from(["room"]))
                    .await
            }
        });

        // Act: S1 subscribes "room" while the unsubscribe waits, then the unsubscribe goes on
        let (unsubscribed, s1_result, changes) =
            subscribe_while_withdrawal_waits(&client, &server_a, unsubscribing).await;

        // Assert: the unsubscribe and S1 succeed, and A keeps S1's subscription
        assert!(unsubscribed.is_ok(), "{unsubscribed:?}");
        assert!(s1_result.is_ok(), "S1 got {s1_result:?}");
        assert!(
            !withdrawn_after_subscribed(&changes),
            "the unsubscribe ended S1's subscription on A: {changes:?}"
        );
    }

    /// Subscribes "room" as S0 and lets it time out unanswered on `server`,
    /// which then sees S0's withdrawal. Returns S0's handler, to answer late.
    async fn time_out_room(client: &Session, server: &Session) -> SubscribeNamespaceHandler {
        let s0 = spawn_subscribe_room(client);
        let SessionEvent::SubscribeNameSpace(unanswered) = next_event(server).await else {
            panic!("expected S0 SUBSCRIBE_NAMESPACE");
        };
        tokio::time::pause();
        let s0_result = s0.await.unwrap();
        tokio::time::resume();
        assert!(
            matches!(s0_result, Err(RequestFailure::Timeout)),
            "S0 got {s0_result:?}"
        );
        let SessionEvent::UnsubscribeNamespace(_) = next_event(server).await else {
            panic!("expected S0's UNSUBSCRIBE_NAMESPACE");
        };
        unanswered
    }

    #[tokio::test]
    async fn a_draft14_late_namespace_ok_keeps_a_subscription_sent_after_its_timeout() {
        // Arrange: S0 times out on the server and is withdrawn, then S1 subscribes "room" and is accepted
        let (client, server) =
            connected_sessions_following_go_away("late-namespace-ok", Version::Draft14).await;
        let late = time_out_room(&client, &server).await;
        subscribe_namespace_accepted(&client, &server, &["room"], NamespaceInterest::Namespaces)
            .await;

        // Act: the server answers S0 late
        late.ok().await.unwrap();
        let withdrawn = tokio::time::timeout(NO_EVENT_TIMEOUT, next_event(&server)).await;

        // Assert: draft-14 withdraws by prefix, so no UNSUBSCRIBE_NAMESPACE may follow
        assert!(
            withdrawn.is_err(),
            "S0's late OK ended S1's subscription on the server: {withdrawn:?}"
        );
    }

    #[tokio::test]
    async fn a_namespace_subscription_sent_while_a_late_namespace_ok_is_withdrawn_stays_subscribed()
    {
        // Arrange: S0 times out on the server; withdrawing its late OK stops before its write
        let (client, server) =
            connected_sessions_following_go_away("late-namespace-ok-race", Version::Draft14).await;
        let late = time_out_room(&client, &server).await;
        client.context().namespace_withdraw_steps.hold();
        let answering = tokio::spawn(async move { late.ok().await });

        // Act: S1 subscribes "room" while the withdrawal waits, then the withdrawal goes on
        let (answered, s1_result, changes) =
            subscribe_while_withdrawal_waits(&client, &server, answering).await;

        // Assert: S1 succeeds, and the server keeps S1's subscription
        assert!(answered.is_ok(), "{answered:?}");
        assert!(s1_result.is_ok(), "S1 got {s1_result:?}");
        assert!(
            !withdrawn_after_subscribed(&changes),
            "S0's late OK ended S1's subscription on the server: {changes:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_draft14_namespace_unanswered_on_the_retired_connection_fails_at_once_and_stays_announced()
     {
        // Arrange: connection 0 leaves "room" unanswered, and GOAWAY moves it to connection 1, which accepts it
        const URL: &str = "moqt://localhost";
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, server_a) = in_memory_connection(
            Version::Draft14,
            |inner| inner,
            Lineage::first(true),
            to_router,
        )
        .await;
        let (event_sender, event_receiver) = session_events::channel();
        let client = Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            Some(Follow {
                reconnect: endpoint.clone(),
                url: URL.to_string(),
                connection_events,
            }),
            None,
            Span::current(),
        );
        let namespace = TrackNamespace::from(["room"]);
        let pending = within(
            client
                .publisher()
                .begin_publish_namespace(namespace.clone()),
        )
        .await
        .unwrap();
        let SessionEvent::PublishNamespace(_unanswered) = next_event(&server_a).await else {
            panic!("expected PUBLISH_NAMESPACE on connection 0");
        };
        server_a.go_away(URL.to_string()).await.unwrap();
        let attempt = endpoint.attempt().await;
        let (connection, control_receiver, server_b) = in_memory_connection(
            Version::Draft14,
            |inner| inner,
            attempt.lineage,
            attempt.to_router,
        )
        .await;
        assert!(
            attempt
                .answer
                .send(Ok((connection, control_receiver)))
                .is_ok()
        );
        let SessionEvent::PublishNamespace(announced) = next_event(&server_b).await else {
            panic!("expected PUBLISH_NAMESPACE on connection 1");
        };
        within(announced.ok()).await.unwrap();
        assert!(within(client.moved_past(0)).await);

        // Act
        let started = tokio::time::Instant::now();
        let accepted = pending.accepted().await;
        let waited = started.elapsed();
        let withdrawn = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;

        // Assert: the retired connection ends the request; connection 1 keeps the namespace
        assert!(
            matches!(accepted, Err(RequestFailure::SessionClosed(_))),
            "{accepted:?} after {waited:?}"
        );
        assert!(client.publishes_namespace(&namespace));
        assert!(withdrawn.is_err(), "connection 1 got {withdrawn:?}");
    }

    /// Keeps the old connection of `client` live by sending it a SUBSCRIBE
    /// from `server_a` and leaving it unanswered.
    async fn keep_old_connection_live(server_a: &Session, client: &Session) -> SubscribeHandler {
        let mut subscriber = server_a.subscriber();
        let _subscribe = tokio::spawn(async move {
            subscriber
                .subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                )
                .await
        });
        let SessionEvent::Subscribe(handler) = next_event(client).await else {
            panic!("expected SUBSCRIBE from the old server");
        };
        handler
    }

    async fn accept_subscribe_namespace(server: &Session) {
        let SessionEvent::SubscribeNameSpace(handler) = next_event(server).await else {
            panic!("expected SUBSCRIBE_NAMESPACE");
        };
        within(handler.ok()).await.unwrap();
    }

    async fn subscribe_namespace(client: &Session, server: &Session, prefix: &str) {
        let subscriber = client.subscriber();
        let (subscribed, ()) = tokio::join!(
            subscriber.subscribe_namespace(
                TrackNamespace::from([prefix]),
                NamespaceInterest::Namespaces
            ),
            accept_subscribe_namespace(server)
        );
        subscribed.unwrap();
    }

    async fn announce_namespace(client: &Session, server: &Session, namespace: &TrackNamespace) {
        let publisher = server.publisher();
        let announced = tokio::spawn({
            let namespace = namespace.clone();
            async move { publisher.publish_namespace(namespace).await }
        });
        let event = next_event(client).await;
        let SessionEvent::PublishNamespace(handler) = event else {
            panic!("expected PUBLISH_NAMESPACE for {namespace}, got {event:?}");
        };
        assert_eq!(&handler.track_namespace, namespace);
        within(handler.ok()).await.unwrap();
        within(announced).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_withdrawal_from_the_previous_connection_keeps_the_new_announcement() {
        for version in DRAFTS {
            // Arrange: the namespace is announced on A, moved to B, and announced on B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-namespace-withdrawal", Hop::within(version)).await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            subscribe_namespace(&client, &server_a, "room").await;
            announce_namespace(&client, &server_a, &namespace).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_subscribe_namespace(&server_b).await;
            within(client.moved_past(0)).await;
            announce_namespace(&client, &server_b, &namespace).await;

            // Act: A withdraws the namespace while its connection is still open
            server_a
                .publisher()
                .publish_namespace_done(namespace.clone())
                .await
                .unwrap();
            let withdrawn = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;

            // Assert: the current connection still announces it, so the application sees no withdrawal
            assert!(
                withdrawn.is_err(),
                "{version:?}: the application got {withdrawn:?}"
            );

            // Act: the current connection withdraws the namespace later
            within(
                server_b
                    .publisher()
                    .publish_namespace_done(namespace.clone()),
            )
            .await
            .unwrap();
            let withdrawn = next_event(&client).await;

            // Assert: the current connection's withdrawal is delivered
            let SessionEvent::PublishNamespaceDone(done) = withdrawn else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_namespace_withdrawn_on_the_previous_connection_before_the_new_announces_it_is_forwarded()
     {
        for version in DRAFTS {
            // Arrange: A announces the namespace, then the session moves to B without an announcement
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "migration-namespace-withdrawn-before-announced",
                Hop::within(version),
            )
            .await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            subscribe_namespace(&client, &server_a, "room").await;
            announce_namespace(&client, &server_a, &namespace).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_subscribe_namespace(&server_b).await;
            within(client.moved_past(0)).await;

            // Act: A withdraws the namespace
            server_a
                .publisher()
                .publish_namespace_done(namespace.clone())
                .await
                .unwrap();
            let withdrawn = next_event(&client).await;

            // Assert: the withdrawal is forwarded
            let SessionEvent::PublishNamespaceDone(done) = withdrawn else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");

            // Act: B announces the namespace afterwards
            announce_namespace(&client, &server_b, &namespace).await;

            // Assert: the announcement is delivered (announce_namespace checked its namespace)
        }
    }

    #[tokio::test]
    async fn a_namespace_never_announced_by_the_new_connection_withdraws_on_the_previous_one() {
        for version in DRAFTS {
            // Arrange: A announces the namespace, then the session moves to B
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "migration-namespace-never-reannounced",
                Hop::within(version),
            )
            .await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            subscribe_namespace(&client, &server_a, "room").await;
            announce_namespace(&client, &server_a, &namespace).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_subscribe_namespace(&server_b).await;
            within(client.moved_past(0)).await;

            // Act: A withdraws the namespace while B never announced it
            server_a
                .publisher()
                .publish_namespace_done(namespace.clone())
                .await
                .unwrap();
            let withdrawn = next_event(&client).await;

            // Assert: the withdrawal is forwarded
            let SessionEvent::PublishNamespaceDone(done) = withdrawn else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_namespace_already_withdrawn_on_the_new_connection_withdraws_again_from_the_previous_one()
     {
        for version in DRAFTS {
            // Arrange: A announces the namespace, then the session moves to B and B announces it
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-namespace-withdrawn-on-new", Hop::within(version))
                .await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            subscribe_namespace(&client, &server_a, "room").await;
            announce_namespace(&client, &server_a, &namespace).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_subscribe_namespace(&server_b).await;
            within(client.moved_past(0)).await;
            announce_namespace(&client, &server_b, &namespace).await;

            // Act: B withdraws the namespace
            within(
                server_b
                    .publisher()
                    .publish_namespace_done(namespace.clone()),
            )
            .await
            .unwrap();
            let from_b = next_event(&client).await;

            // Assert: the withdrawal on the current connection is delivered
            let SessionEvent::PublishNamespaceDone(done) = from_b else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE from B, got {from_b:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");

            // Act: A withdraws it afterwards
            server_a
                .publisher()
                .publish_namespace_done(namespace.clone())
                .await
                .unwrap();
            let from_a = next_event(&client).await;

            // Assert: B has no live announcement left, so A's withdrawal is forwarded
            let SessionEvent::PublishNamespaceDone(done) = from_a else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE from A, got {from_a:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_withdrawal_from_the_previous_connection_is_checked_against_the_current_one_after_a_second_move()
     {
        for version in DRAFTS {
            // Arrange: A announces, the session moves to B, B announces, then the session moves to C
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-namespace-second-move", Hop::within(version)).await;
            let namespace = TrackNamespace::from(["room", "alice"]);
            subscribe_namespace(&client, &server_a, "room").await;
            announce_namespace(&client, &server_a, &namespace).await;
            let _kept_a = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_subscribe_namespace(&server_b).await;
            within(client.moved_past(0)).await;
            announce_namespace(&client, &server_b, &namespace).await;
            let _kept_b = keep_old_connection_live(&server_b, &client).await;
            let (port_c, accept_c) = spawn_server("migration-namespace-second-move-c", version);
            server_b
                .go_away(format!("moqt://127.0.0.1:{port_c}"))
                .await
                .unwrap();
            let server_c = accept_c.await.unwrap();
            accept_subscribe_namespace(&server_c).await;
            within(client.moved_past(1)).await;
            let retired = next_event(&client).await;
            assert!(
                matches!(retired, SessionEvent::Unsubscribe(_)),
                "{version:?}: expected UNSUBSCRIBE from the retired connection, got {retired:?}"
            );
            announce_namespace(&client, &server_c, &namespace).await;

            // Act: B withdraws the namespace while its connection is still open
            server_b
                .publisher()
                .publish_namespace_done(namespace.clone())
                .await
                .unwrap();
            let withdrawn = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;

            // Assert: C still announces it, so the application sees no withdrawal
            assert!(
                withdrawn.is_err(),
                "{version:?}: the application got {withdrawn:?}"
            );

            // Act: C withdraws the namespace later
            within(
                server_c
                    .publisher()
                    .publish_namespace_done(namespace.clone()),
            )
            .await
            .unwrap();
            let withdrawn = next_event(&client).await;

            // Assert: the current connection's withdrawal is delivered
            let SessionEvent::PublishNamespaceDone(done) = withdrawn else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {withdrawn:?}");
            };
            assert_eq!(done.track_namespace, namespace, "{version:?}");
        }
    }

    #[tokio::test]
    async fn cancelling_a_carried_namespace_withdraws_it_on_the_old_connection_only() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-cancel-carried-namespace", Hop::within(version))
                .await;
            let publisher = client.publisher();
            let announced = tokio::spawn(async move {
                publisher
                    .publish_namespace(TrackNamespace::from(["room"]))
                    .await
            });
            let SessionEvent::PublishNamespace(handler) = next_event(&server_a).await else {
                panic!("expected PUBLISH_NAMESPACE on A");
            };
            within(handler.ok()).await.unwrap();
            within(announced).await.unwrap().unwrap();
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected PUBLISH_NAMESPACE on B");
            };
            within(announced_b.ok()).await.unwrap();
            within(client.moved_past(0)).await;

            // Act
            within(server_b.publisher().publish_namespace_cancel(
                TrackNamespace::from(["room"]),
                RequestErrorCode::Uninterested,
                "gone".into(),
            ))
            .await
            .unwrap();
            let event = next_event(&client).await;

            // Assert: the old connection gets PUBLISH_NAMESPACE_DONE, the cancelling one does not
            assert!(
                matches!(event, SessionEvent::PublishNamespaceCancel(_)),
                "{version:?}: {event:?}"
            );
            let done = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                loop {
                    if let SessionEvent::PublishNamespaceDone(done) =
                        server_a.receive_event().await.unwrap()
                    {
                        break done;
                    }
                }
            })
            .await
            .expect("PUBLISH_NAMESPACE_DONE on the old connection");
            assert_eq!(done.track_namespace, TrackNamespace::from(["room"]));
            let on_b = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
            assert!(
                on_b.is_err(),
                "{version:?}: the cancelling connection got {on_b:?}"
            );
        }
    }

    #[tokio::test]
    async fn ending_one_of_two_carried_announcements_of_a_namespace_keeps_the_other() {
        // Arrange: draft-14 cancels by namespace, so only draft-18 ends one request
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-end-one-of-two-namespaces",
            Hop::within(Version::Draft18),
        )
        .await;
        let mut on_a = Vec::new();
        for _ in 0..2 {
            on_a.push(announce_room(&client, &server_a).await.request_id());
        }
        let _kept = keep_old_connection_live(&server_a, &client).await;
        let server_b = server_b.named_by(&server_a).await;
        for _ in 0..2 {
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected PUBLISH_NAMESPACE on B");
            };
            within(announced_b.ok()).await.unwrap();
        }
        within(client.moved_past(0)).await;

        // Act: ends the request stream of one of the two
        within(server_b.publisher().publish_namespace_cancel(
            TrackNamespace::from(["room"]),
            RequestErrorCode::Uninterested,
            "gone".into(),
        ))
        .await
        .unwrap();
        let event = next_event(&client).await;

        // Assert
        assert!(
            matches!(event, SessionEvent::PublishNamespaceCancel(_)),
            "{event:?}"
        );
        let SessionEvent::PublishNamespaceDone(done) = next_event(&server_a).await else {
            panic!("expected the ended request to be withdrawn on A");
        };
        assert!(on_a.contains(&done.request_id.unwrap()));
        let after = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.receive_event()).await;
        assert!(after.is_err(), "the old connection got {after:?}");
        assert!(client.publishes_namespace(&TrackNamespace::from(["room"])));
        assert_eq!(
            client.context().carried_published_namespaces(),
            [TrackNamespace::from(["room"])]
        );
    }

    #[tokio::test]
    async fn requests_ended_on_different_connections_are_each_withdrawn_on_the_other() {
        // Arrange: both requests carried from A to B
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-each-connection-ends-a-namespace-request",
            Hop::within(Version::Draft18),
        )
        .await;
        let a0 = announce_room(&client, &server_a).await.request_id();
        let a1 = announce_room(&client, &server_a).await.request_id();
        let _kept = keep_old_connection_live(&server_a, &client).await;
        let server_b = server_b.named_by(&server_a).await;
        let mut on_b = Vec::new();
        for _ in 0..2 {
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected PUBLISH_NAMESPACE on B");
            };
            within(announced_b.ok()).await.unwrap();
            on_b.push(announced_b.request_id());
        }
        within(client.moved_past(0)).await;

        // Act / Assert: A ends the first, so B is told of that one
        end_request(&server_a, a0).await;
        let SessionEvent::PublishNamespaceDone(done) = next_event(&server_b).await else {
            panic!("expected PUBLISH_NAMESPACE_DONE on B");
        };
        assert_eq!(done.request_id, Some(on_b[0]));

        // Act / Assert: B ends the second, so A is told of that one
        end_request(&server_b, on_b[1]).await;
        let SessionEvent::PublishNamespaceDone(done) = next_event(&server_a).await else {
            panic!("expected PUBLISH_NAMESPACE_DONE on A");
        };
        assert_eq!(done.request_id, Some(a1));
        assert!(!client.publishes_namespace(&TrackNamespace::from(["room"])));
    }

    #[tokio::test]
    async fn refusing_a_carried_announcement_keeps_a_newer_one_of_the_namespace() {
        for version in DRAFTS {
            // Arrange: the first is unanswered on A and accepted on B, the
            // second is announced on B only
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                &format!("migration-refuse-one-of-two-namespaces-{version:?}"),
                Hop::within(version),
            )
            .await;
            let pending = within(
                client
                    .publisher()
                    .begin_publish_namespace(TrackNamespace::from(["room"])),
            )
            .await
            .unwrap();
            let SessionEvent::PublishNamespace(first_on_a) = next_event(&server_a).await else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE on A");
            };
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::PublishNamespace(first_on_b) = next_event(&server_b).await else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE on B");
            };
            within(first_on_b.ok()).await.unwrap();
            within(client.moved_past(0)).await;
            announce_room(&client, &server_b).await;

            // Act
            let answered = tokio::spawn(pending.accepted());
            within(first_on_a.error(RequestErrorCode::Unauthorized, "no".into()))
                .await
                .unwrap();
            assert!(within(answered).await.unwrap().is_err());

            // Assert: only request streams can withdraw the first from B
            if version != Version::Draft14 {
                let SessionEvent::PublishNamespaceDone(done) = next_event(&server_b).await else {
                    panic!("expected PUBLISH_NAMESPACE_DONE on B");
                };
                assert_eq!(done.request_id, Some(first_on_b.request_id()));
            }
            let after = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
            assert!(after.is_err(), "{version:?}: B got {after:?}");
            assert!(client.publishes_namespace(&TrackNamespace::from(["room"])));
        }
    }

    /// Announces `room` and has `server` accept it.
    async fn announce_room(client: &Session, server: &Session) -> PublishNamespaceHandler {
        let publisher = client.publisher();
        let announced = tokio::spawn(async move {
            publisher
                .publish_namespace(TrackNamespace::from(["room"]))
                .await
        });
        let SessionEvent::PublishNamespace(handler) = next_event(server).await else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        within(handler.ok()).await.unwrap();
        within(announced).await.unwrap().unwrap();
        handler
    }

    /// Has `server` end the draft-18 request stream `request_id`.
    async fn end_request(server: &Session, request_id: u64) {
        server
            .publisher()
            .session
            .connection()
            .control
            .notify(Notification::Unsubscribe(Unsubscribe { request_id }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_namespace_announced_on_the_new_connection_withdraws_it_nowhere() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-cancel-new-namespace", Hop::within(version)).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let server_b = server_b.named_by(&server_a).await;
            within(client.moved_past(0)).await;
            let pending = within(
                client
                    .publisher()
                    .begin_publish_namespace(TrackNamespace::from(["room"])),
            )
            .await
            .unwrap();
            let SessionEvent::PublishNamespace(handler) = next_event(&server_b).await else {
                panic!("expected PUBLISH_NAMESPACE on B");
            };
            within(handler.ok()).await.unwrap();
            within(pending.accepted()).await.unwrap();

            // Act
            within(server_b.publisher().publish_namespace_cancel(
                TrackNamespace::from(["room"]),
                RequestErrorCode::Uninterested,
                "gone".into(),
            ))
            .await
            .unwrap();
            let event = next_event(&client).await;

            // Assert: neither connection gets PUBLISH_NAMESPACE_DONE
            assert!(
                matches!(event, SessionEvent::PublishNamespaceCancel(_)),
                "{version:?}: {event:?}"
            );
            let on_a = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.receive_event()).await;
            assert!(
                on_a.is_err(),
                "{version:?}: the old connection got {on_a:?}"
            );
            let on_b = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
            assert!(
                on_b.is_err(),
                "{version:?}: the cancelling connection got {on_b:?}"
            );
        }
    }

    #[tokio::test]
    async fn requests_of_the_new_server_get_ids_apart_from_those_of_the_first() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-ids-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-ids-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let first = async {
                let mut subscriber = server_a.subscriber();
                let _ = subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "a".into(),
                        SubscribeOption::default(),
                    )
                    .await;
            };
            let (_, from_a) = tokio::join!(
                tokio::time::timeout(NO_EVENT_TIMEOUT, first),
                next_subscribe(&client)
            );
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            let second = async {
                let mut subscriber = server_b.subscriber();
                let _ = subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "b".into(),
                        SubscribeOption::default(),
                    )
                    .await;
            };
            let (_, from_b) = tokio::join!(
                tokio::time::timeout(NO_EVENT_TIMEOUT, second),
                next_subscribe(&client)
            );

            // Assert: the servers' first requests share a wire id but get distinct logical ids
            assert_ne!(from_a.request_id(), from_b.request_id());
            assert_eq!(from_a.track_name, "a");
            assert_eq!(from_b.track_name, "b");
        }
    }

    async fn serve_subscribe_with_alias(client: &Session) -> (u64, Subscription) {
        let SessionEvent::Subscribe(handler) = next_event(client).await else {
            panic!("expected SUBSCRIBE");
        };
        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
        (track_alias, handler.into_subscription(track_alias))
    }

    #[tokio::test]
    async fn an_update_the_move_cuts_off_on_the_old_server_succeeds() {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect("migration-update-cut-off", Hop::within(Version::Draft18)).await;
        let (subscription, _sender, _served) = subscribe(&client, &server_a).await;
        let subscriber = client.subscriber();

        // Act: the old server moves the session without answering
        let updating = subscriber.update_forward(&subscription, false);
        let moving = async {
            let SessionEvent::SubscribeUpdate(unanswered) = next_event(&server_a).await else {
                panic!("expected REQUEST_UPDATE");
            };
            let server_b = server_b.named_by(&server_a).await;
            let _resubscribed = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(0)).await);
            // Dropped, it would answer.
            (server_a, server_b, unanswered)
        };
        let (updating, moving) = (Box::pin(updating), Box::pin(moving));
        let (updated, _) = within(async { tokio::join!(updating, moving) }).await;

        // Assert: the new server took the subscription over with the update
        updated.unwrap();
    }

    /// The previous connection closes between the snapshot of the connections
    /// and the write to it.
    #[tokio::test]
    async fn an_update_the_retired_connection_takes_no_longer_succeeds() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-update-unsent", Hop::within(version)).await;
            let (subscription, _sender, _served) = subscribe(&client, &server_a).await;
            let _receiver = client
                .subscriber()
                .accept_data_receiver(&subscription)
                .await
                .unwrap();
            let server_b = server_b.named_by(&server_a).await;
            let _resubscribed = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(0)).await);
            let previous = client.context().live_connections()[1].clone();
            client.context().update_steps.hold_all();

            // Act
            let subscriber = client.subscriber();
            let updating = tokio::spawn({
                let subscription = subscription.clone();
                async move { subscriber.update_forward(&subscription, false).await }
            });
            release_until(&client, |step| step == UpdateStep::Send { generation: 0 }).await;
            within(previous.transport.closed()).await;
            client.context().update_steps.pass();
            let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                panic!("{version:?}: expected the update on the new connection");
            };
            handler.ok(None);

            // Assert
            within(updating).await.unwrap().unwrap();
        }
    }

    /// The drafts whose peer answers an update.
    fn answering_drafts() -> impl Iterator<Item = Version> {
        DRAFTS
            .into_iter()
            .filter(|version| *version != Version::Draft14)
    }

    /// Moves a subscription from `a` to `b` while `a` still sends a subgroup,
    /// which keeps the previous connection open.
    async fn moved_while_a_sends(
        version: Version,
        a: (u16, tokio::task::JoinHandle<Session>),
        b: (u16, tokio::task::JoinHandle<Session>),
    ) -> (Session, Session, Session, Subscription, impl Sized) {
        let client = connect(a.0, version).await;
        let server_a = a.1.await.unwrap();
        let (subscription, sender, served) = subscribe(&client, &server_a).await;
        let mut reader = client.subscriber().track_reader(&subscription);
        let mut group = open_subgroup(&sender, 5).await;
        send_payload(&mut group, b"old").await;
        next_payload(&mut reader).await;
        server_a
            .go_away(format!("moqt://127.0.0.1:{}", b.0))
            .await
            .unwrap();
        let server_b = b.1.await.unwrap();
        let resubscribed = serve_subscribe(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        let kept = (sender, served, reader, group, resubscribed);
        (client, server_a, server_b, subscription, kept)
    }

    #[tokio::test]
    async fn an_update_does_not_wait_for_the_previous_server() {
        for version in answering_drafts() {
            // Arrange
            let name = format!("migration-update-previous-{version:?}");
            let (client, server_a, server_b, subscription, _kept) = moved_while_a_sends(
                version,
                spawn_server(&format!("{name}-a"), version),
                spawn_server(&format!("{name}-b"), version),
            )
            .await;

            // Act: only the new server answers
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let answering = async {
                let unanswered = next_event(&server_a).await;
                let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                    panic!("{version:?}: expected REQUEST_UPDATE on the new connection");
                };
                handler.ok(None);
                // Dropped, it would answer.
                unanswered
            };
            let (updated, _unanswered) = within(async { tokio::join!(updating, answering) }).await;

            // Assert
            updated.unwrap();
        }
    }

    #[tokio::test]
    async fn an_update_does_not_wait_for_the_previous_connection_s_credit() {
        // Arrange: the previous connection's update credit is taken
        let (client, _server_a, server_b, subscription, _kept) = moved_while_a_sends(
            Version::Draft23,
            spawn_server("migration-update-credit-a", Version::Draft23),
            spawn_server("migration-update-credit-b", Version::Draft23),
        )
        .await;
        let previous = client.context().live_connections()[1].clone();
        let _credit = within(previous.control.admit_update(subscription.request_id()))
            .await
            .unwrap();

        // Act
        let subscriber = client.subscriber();
        let updating = subscriber.update_forward(&subscription, false);
        let answering = async {
            let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                panic!("expected REQUEST_UPDATE on the new connection");
            };
            handler.ok(None);
        };
        let (updated, ()) = within(async { tokio::join!(updating, answering) }).await;

        // Assert
        updated.unwrap();
    }

    #[tokio::test]
    async fn a_pending_update_answer_keeps_no_dropped_session_open() {
        for version in answering_drafts() {
            // Arrange: the answer of an update is waited for elsewhere
            let (port, accept) =
                spawn_server(&format!("migration-update-dropped-{version:?}"), version);
            let client = connect(port, version).await;
            let server = accept.await.unwrap();
            let (subscription, _sender, _served) = subscribe(&client, &server).await;
            let answer = client
                .subscriber()
                .send_forward_update(&subscription, false)
                .await
                .unwrap();
            let answer = tokio::spawn(answer);
            let _unanswered = next_event(&server).await;

            // Act
            drop(client);

            // Assert
            within(server.closed()).await;
            assert!(within(answer).await.unwrap().is_err(), "{version:?}");
        }
    }

    #[tokio::test]
    async fn an_update_to_a_server_that_closes_before_the_move_commits_succeeds() {
        for version in answering_drafts() {
            // Arrange
            let name = format!("migration-update-closed-{version:?}");
            let (port_a, accept_a) = spawn_server(&format!("{name}-a"), version);
            let (port_b, accept_b) = spawn_server(&format!("{name}-b"), version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, _sender, _served) = subscribe(&client, &server_a).await;
            let previous = client.context().connection();

            // Act: it is gone before the new server answers the SUBSCRIBE
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let moving = async {
                let unanswered = next_event(&server_a).await;
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port_b}"))
                    .await
                    .unwrap();
                let server_b = accept_b.await.unwrap();
                let SessionEvent::Subscribe(resubscribe) = next_event(&server_b).await else {
                    panic!("{version:?}: expected SUBSCRIBE");
                };
                server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
                previous.transport.closed().await;
                resubscribe.ok(0, ContentExists::False).await.unwrap();
                (server_b, unanswered)
            };
            let (updated, _servers) = within(async { tokio::join!(updating, moving) }).await;

            // Assert: the new server took the subscription over with the update
            updated.unwrap();
        }
    }

    #[tokio::test]
    async fn an_update_cut_off_by_a_lost_connection_succeeds_once_the_session_reconnects() {
        for version in answering_drafts() {
            // Arrange
            let (port, mut sessions, _accept) = spawn_reconnectable_server_for(
                &format!("migration-update-lost-{version:?}"),
                version,
            );
            let tokens = numbered_tokens(Arc::new(AtomicU64::new(0)));
            let client = connect_with_version(port, tokens, version).await;
            let (_, first) = next_session(&mut sessions).await;
            let (subscription, _sender, _served) = subscribe(&client, &first).await;

            // Act
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let reconnecting = async {
                let unanswered = next_event(&first).await;
                first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
                let (_, second) = next_session(&mut sessions).await;
                let resubscribed = serve_subscribe(&second).await;
                (second, resubscribed, unanswered)
            };
            let (updated, _second) = within(async { tokio::join!(updating, reconnecting) }).await;

            // Assert
            updated.unwrap();
        }
    }

    #[tokio::test]
    async fn a_filter_update_the_previous_server_takes_no_filters_of_succeeds() {
        // Arrange: the previous server allows one filter range, the new one 8
        let (client, _server_a, server_b, subscription, _kept) = moved_while_a_sends(
            Version::Draft23,
            spawn_server_advertising("migration-update-ranges-a", Version::Draft23, 1),
            spawn_server_advertising("migration-update-ranges-b", Version::Draft23, 8),
        )
        .await;
        let objects = RangeFilter::new(0, FilterTarget::ObjectId, vec![0..=0, 2..=2]).unwrap();
        let change = RangeFilterUpdate::new(vec![RangeFilterChange::Set(objects)]).unwrap();

        // Act
        let subscriber = client.subscriber();
        let updating = subscriber.update_range_filters(&subscription, change);
        let answering = async {
            let SessionEvent::SubscribeUpdate(handler) = next_event(&server_b).await else {
                panic!("expected REQUEST_UPDATE on the new connection");
            };
            handler.ok(None);
        };
        let (updated, ()) = within(async { tokio::join!(updating, answering) }).await;

        // Assert
        updated.unwrap();
    }

    #[tokio::test]
    async fn an_update_cut_off_by_a_second_move_the_next_server_refuses_succeeds() {
        for version in answering_drafts() {
            // Arrange: A still sends a subgroup, so it outlives the first move,
            // and B sends one of another track, so it outlives the second
            let name = format!("migration-update-refused-{version:?}");
            let (port_a, accept_a) = spawn_server(&format!("{name}-a"), version);
            let (port_b, accept_b) = spawn_server(&format!("{name}-b"), version);
            let (port_c, accept_c) = spawn_server(&format!("{name}-c"), version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender, _served) = subscribe(&client, &server_a).await;
            let mut reader = client.subscriber().track_reader(&subscription);
            let mut group = open_subgroup(&sender, 5).await;
            send_payload(&mut group, b"old").await;
            next_payload(&mut reader).await;
            let mut subscriber = client.subscriber();
            let (other, _served_other) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "other".into(),
                        SubscribeOption::default()
                    ),
                    serve_subscribe(&server_a)
                )
            })
            .await;
            let other = other.unwrap();
            let mut other_reader = client.subscriber().track_reader(&other);

            // Act: B takes the subscription over, C refuses it
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let moving = async {
                let unanswered = next_event(&server_a).await;
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port_b}"))
                    .await
                    .unwrap();
                let server_b = accept_b.await.unwrap();
                let mut served = Vec::new();
                for _ in 0..2 {
                    let SessionEvent::Subscribe(handler) = next_event(&server_b).await else {
                        panic!("{version:?}: expected SUBSCRIBE");
                    };
                    let track_name = handler.track_name.clone();
                    let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                    served.push((track_name, handler.into_subscription(track_alias)));
                }
                let (_, on_b) = served
                    .iter()
                    .find(|(track_name, _)| track_name == "other")
                    .unwrap();
                assert!(within(client.moved_past(0)).await);
                let sender_b = server_b.publisher().create_stream(on_b);
                let mut group_b = open_subgroup(&sender_b, 6).await;
                send_payload(&mut group_b, b"new").await;
                next_payload(&mut other_reader).await;
                server_b
                    .go_away(format!("moqt://127.0.0.1:{port_c}"))
                    .await
                    .unwrap();
                let server_c = accept_c.await.unwrap();
                // The move asks again until its time is up.
                let refusing = async {
                    loop {
                        let SessionEvent::Subscribe(handler) = next_event(&server_c).await else {
                            continue;
                        };
                        if handler.track_name == "other" {
                            handler.ok(0, ContentExists::False).await.unwrap();
                        } else {
                            handler
                                .error(RequestErrorCode::Unauthorized, "not here".to_string())
                                .await
                                .unwrap();
                        }
                    }
                };
                tokio::select! {
                    () = refusing => {}
                    moved = within(client.moved_past(1)) => assert!(moved),
                }
                (server_b, server_c, served, sender_b, group_b, unanswered)
            };
            let (updated, _servers) = within(async { tokio::join!(updating, moving) }).await;

            // Assert: it goes on at B, which has the update
            updated.unwrap();
        }
    }

    #[tokio::test]
    async fn a_new_group_request_the_previous_connection_takes_no_longer_succeeds() {
        for version in answering_drafts() {
            // Arrange: both servers publish a track with DYNAMIC_GROUPS
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-new-group", Hop::within(version)).await;
            let mut origins = Vec::new();
            for _ in 0..2 {
                let origin = OriginalPublisher::default();
                let (namespace, track) = (TrackNamespace::from(["ns"]), TrackName::from("track"));
                origin
                    .ensure_track(&namespace, &track, 0, Retention::NewestOnly)
                    .await
                    .unwrap();
                origin
                    .accept_new_group_requests(&namespace, &track, Default::default())
                    .await
                    .unwrap();
                origins.push(origin);
            }
            let mut subscriber = client.subscriber();
            let (subscription, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default()
                    ),
                    async {
                        let event = next_event(&server_a).await;
                        origins[0].handle(event).await;
                    }
                )
            })
            .await;
            let subscription = subscription.unwrap();
            let _receiver = client
                .subscriber()
                .accept_data_receiver(&subscription)
                .await
                .unwrap();
            let server_b = server_b.named_by(&server_a).await;
            let event = next_event(&server_b).await;
            origins[1].handle(event).await;
            assert!(within(client.moved_past(0)).await);
            client.context().live_connections()[1].close(TerminationErrorCode::NoError, "");

            // Act
            let sent = client
                .subscriber()
                .request_new_group(&subscription, None)
                .await;

            // Assert
            assert!(sent.unwrap(), "{version:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_cut_off_by_a_close_one_poll_does_not_see_waits_for_the_move() {
        for version in answering_drafts() {
            // Arrange
            let (client, server_a, endpoint) = in_memory_migration_over(version, |transport| {
                Box::new(ClosedOnASecondPoll(transport))
            })
            .await;
            let (subscription, _served) = subscribe_track(&client, &server_a, "track").await;

            // Act: the old server is gone before the new one answers the SUBSCRIBE
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let moving = async {
                let unanswered = next_event(&server_a).await;
                let server_b = go_to_next_server(&server_a, &endpoint, version).await;
                let SessionEvent::Subscribe(resubscribe) = next_event(&server_b).await else {
                    panic!("{version:?}: expected SUBSCRIBE");
                };
                server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
                // Lets the client see the close first.
                for _ in 0..1000 {
                    tokio::task::yield_now().await;
                }
                resubscribe.ok(0, ContentExists::False).await.unwrap();
                (server_b, unanswered)
            };
            let (updated, _servers) = within(async { tokio::join!(updating, moving) }).await;

            // Assert
            updated.unwrap();
        }
    }

    #[tokio::test]
    async fn an_update_only_the_previous_server_got_fails_when_it_closes() {
        for version in answering_drafts() {
            // Arrange: B ends the subscription while A, still sending, is open
            let name = format!("migration-update-ended-{version:?}");
            let (port_a, accept_a) = spawn_server(&format!("{name}-a"), version);
            let (port_b, accept_b) = spawn_server(&format!("{name}-b"), version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender, _served) = subscribe(&client, &server_a).await;
            let mut reader = client.subscriber().track_reader(&subscription);
            let mut group = open_subgroup(&sender, 5).await;
            send_payload(&mut group, b"old").await;
            next_payload(&mut reader).await;
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let (_sender_b, _, served_b) = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(0)).await);
            server_b
                .publisher()
                .publish_done(&served_b, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let SessionEvent::PublishDone(_) = next_event(&client).await else {
                panic!("{version:?}: expected PublishDone");
            };

            // Act
            let subscriber = client.subscriber();
            let updating = subscriber.update_forward(&subscription, false);
            let closing = async {
                let SessionEvent::SubscribeUpdate(unanswered) = next_event(&server_a).await else {
                    panic!("{version:?}: expected REQUEST_UPDATE on the previous connection");
                };
                server_a.close_with_error(TerminationErrorCode::InternalError, "gone");
                unanswered
            };
            let (updated, _unanswered) = within(async { tokio::join!(updating, closing) }).await;

            // Assert: B never got the update
            assert!(updated.is_err(), "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_subscription_made_after_migration_gets_logical_ids() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-subscribe-logical", Hop::within(version))
                .await;
            let server_b = server_b.named_by(&server_a).await;
            within(client.moved_past(0)).await;

            // Act
            let mut subscriber = client.subscriber();
            let (subscription, (_, _, served)) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default()
                    ),
                    serve_subscribe(&server_b)
                )
            })
            .await;
            let subscription = subscription.unwrap();

            // Assert: the application sees logical ids, not the wire ids of the new connection
            assert_ne!(
                subscription.request_id(),
                served.request_id(),
                "{version:?}"
            );
            assert_ne!(
                subscription.track_alias(),
                served.track_alias(),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn tracks_served_for_the_new_server_get_aliases_apart_from_those_of_the_first() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-aliases-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-aliases-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let mut subscriber_a = server_a.subscriber();
            let (_, (alias_a, _)) = tokio::join!(
                subscriber_a.subscribe(
                    TrackNamespace::from(["ns"]),
                    "a".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe_with_alias(&client)
            );
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            let mut subscriber_b = server_b.subscriber();
            let (subscribed_b, (alias_b, served_b)) = tokio::join!(
                subscriber_b.subscribe(
                    TrackNamespace::from(["ns"]),
                    "b".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe_with_alias(&client)
            );
            let sender_b = client.publisher().create_stream(&served_b);
            let mut group_1 = open_subgroup(&sender_b, 1).await;
            send_payload(&mut group_1, b"b1-0").await;
            let mut reader_b = subscribed_track_reader(&server_b, &subscribed_b.unwrap()).await;
            let on_b = next_payload(&mut reader_b).await;

            // Assert: aliases this side assigns continue across connections, so the new server's differs
            assert_ne!(alias_a, alias_b);
            assert_eq!(served_b.track_alias(), alias_b);
            assert_eq!(on_b, payload(1, b"b1-0"));
        }
    }

    async fn publish(client: &Session, server: &Session) -> (Subscription, Subscription) {
        let publisher = client.publisher();
        let (announced, ()) = tokio::join!(
            publisher.publish_namespace(TrackNamespace::from(["ns"])),
            accept_namespace(server)
        );
        announced.unwrap();
        let (published, accepted) = tokio::join!(
            publisher.publish(
                TrackNamespace::from(["ns"]),
                "track".into(),
                PublishOption::default()
            ),
            accept_publish(server)
        );
        (published.unwrap(), accepted)
    }

    async fn next_group_payload(server: &Session, subscription: &Subscription) -> Bytes {
        let mut reader = subscribed_track_reader(server, subscription).await;
        within(reader.next_object())
            .await
            .unwrap()
            .expect("track still open")
            .payload
    }

    async fn assert_publishes_on_the_new_server(name: &str, hop: Hop) {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(name, hop).await;
        let (published, accepted_a) = publish(&client, &server_a).await;
        let mut writer = TrackWriter::new(client.publisher().create_stream(&published), 0);

        // Act
        let server_b = server_b.named_by(&server_a).await;
        accept_namespace(&server_b).await;
        let accepted_b = accept_publish(&server_b).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        writer
            .write_group(Bytes::from_static(b"both"))
            .await
            .unwrap();
        let on_a = next_group_payload(&server_a, &accepted_a).await;
        let on_b = next_group_payload(&server_b, &accepted_b).await;
        let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, server_a.closed()).await;
        server_a
            .subscriber()
            .unsubscribe(&accepted_a)
            .await
            .unwrap();
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;
        let unsubscribe_seen = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;

        // Assert: A's UNSUBSCRIBE only drops A, so the application sees nothing
        assert_eq!(on_a, Bytes::from_static(b"both"));
        assert_eq!(on_b, Bytes::from_static(b"both"));
        assert!(
            still_open.is_err(),
            "A must stay open while it takes the track"
        );
        assert_eq!(close.expect("A closed once it unsubscribed").code, Some(0));
        assert!(unsubscribe_seen.is_err(), "{unsubscribe_seen:?}");
    }

    #[tokio::test]
    async fn answers_requests_on_the_new_connection_while_migration_waits_for_carried_requests() {
        for version in DRAFTS {
            // Arrange: the client carries a subscription, and the new server
            // answers its re-subscribe only after the client answers the new
            // server's own SUBSCRIBE.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-answers-new-connection",
                Hop::within(version),
            )
            .await;
            let (_subscription, _sender, _served) = subscribe(&client, &server_a).await;
            let answer_new_server = async {
                loop {
                    match client.receive_event().await.unwrap() {
                        SessionEvent::Subscribe(handler) => {
                            handler.ok(0, ContentExists::False).await.unwrap();
                            return true;
                        }
                        _ => continue,
                    }
                }
            };
            let move_session = async {
                let port = server_b.port;
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
                let server_b = server_b.accept.await.unwrap();
                let mut subscriber_b = server_b.subscriber();
                let (handler, subscribed) = tokio::join!(
                    async {
                        loop {
                            match server_b.receive_event().await.unwrap() {
                                SessionEvent::Subscribe(handler) => return handler,
                                _ => continue,
                            }
                        }
                    },
                    subscriber_b.subscribe(
                        TrackNamespace::from(["ns"]),
                        "asked".into(),
                        SubscribeOption::default(),
                    )
                );
                subscribed.unwrap();
                handler.ok(0, ContentExists::False).await.unwrap();
                client.moved_past(0).await
            };

            // Act: the migration must commit without waiting for the old
            // server to release the client.
            let (moved, answered) =
                within(async { tokio::join!(move_session, answer_new_server) }).await;

            // Assert: the new server's SUBSCRIBE was answered during the
            // migration, letting both sides finish.
            assert!(answered, "{version:?}");
            assert!(moved, "{version:?}");
        }
    }

    #[tokio::test]
    async fn go_away_publishes_on_the_new_server_and_sends_to_both_until_the_old_one_unsubscribes()
    {
        for version in DRAFTS {
            assert_publishes_on_the_new_server("session-migration-publish", Hop::within(version))
                .await;
        }
    }

    #[tokio::test]
    async fn go_away_from_a_draft18_server_publishes_on_a_draft14_server() {
        assert_publishes_on_the_new_server("session-migration-publish-18-14", DRAFT18_TO_DRAFT14)
            .await;
    }

    #[tokio::test]
    async fn go_away_from_a_draft14_server_publishes_on_a_draft18_server() {
        assert_publishes_on_the_new_server("session-migration-publish-14-18", DRAFT14_TO_DRAFT18)
            .await;
    }

    #[tokio::test]
    async fn a_subscription_served_on_the_old_server_ends_when_that_server_closes() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-served-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-served-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let mut subscriber_a = server_a.subscriber();
            let (_, (_, _, served)) = tokio::join!(
                subscriber_a.subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe(&client)
            );
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let _server_b = accept_b.await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            server_a.close_with_error(TerminationErrorCode::NoError, "");
            let event = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.receive_event()).await;

            // Assert
            let Ok(Ok(SessionEvent::Unsubscribe(handler))) = event else {
                panic!("expected UNSUBSCRIBE, got {event:?}");
            };
            assert_eq!(handler.subscribe_id(), served.request_id());
        }
    }

    #[tokio::test]
    async fn follow_ups_queued_before_carry_use_the_original_publish_id() {
        // Arrange: the stream task reads follow-ups before the migration
        // task has recorded the PUBLISH_OK on the new connection.
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-queued-unsubscribe",
            Hop::within(Version::Draft18),
        )
        .await;
        let _server_b = server_b.named_by(&server_a).await;
        assert!(within(client.moved_past(0)).await);
        let connection = client.context().connection();
        let original = LogicalId::new(2);
        let wire = 0;
        let (update, _answer) = SubscribeUpdateHandler::answered(
            client.context().clone(),
            &connection,
            SubscribeUpdate {
                request_id: 1,
                subscription_request_id: wire,
                start_location: location(0, 0),
                end_group: 0,
                subscriber_priority: 1,
                forward: true,
                authorization_tokens: vec![],
                delivery_timeout: None,
                new_group_request: None,
                range_filters: Default::default(),
            },
            None,
        );
        let handler = UnsubscribeHandler::new(client.context().clone(), wire);

        // Act: the router starts draining the queued events after carry.
        connection.carry(original, wire);
        connection
            .event_sender
            .send(SessionEvent::SubscribeUpdate(update))
            .unwrap();
        connection
            .event_sender
            .send(SessionEvent::Unsubscribe(handler))
            .unwrap();

        // Assert
        let SessionEvent::SubscribeUpdate(update) = next_event(&client).await else {
            panic!("expected REQUEST_UPDATE");
        };
        assert_eq!(update.subscription_request_id(), original.get());
        let SessionEvent::Unsubscribe(handler) = next_event(&client).await else {
            panic!("expected UNSUBSCRIBE");
        };
        assert_eq!(handler.subscribe_id(), original.get());
    }

    /// Announces `mine`, whose re-announcement on B holds a move before the
    /// carried SUBSCRIBEs.
    async fn announce_mine(client: &Session, server_a: &Session) {
        let publisher = client.publisher();
        let (announced, ()) = within(async {
            tokio::join!(
                publisher.publish_namespace(TrackNamespace::from(["mine"])),
                accept_namespace(server_a)
            )
        })
        .await;
        announced.unwrap();
    }

    /// Sends the client to B, which holds the carried PUBLISH_NAMESPACE.
    async fn hold_move(
        server_b: NextServer,
        server_a: &Session,
    ) -> (Session, PublishNamespaceHandler) {
        let server_b = server_b.named_by(server_a).await;
        let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
            panic!("expected carried PUBLISH_NAMESPACE");
        };
        (server_b, announced_b)
    }

    /// B PUBLISHes ns/`track` and the client's application accepts it.
    async fn publish_reaches_application(
        server_b: &Session,
        client: &Session,
        version: Version,
        track: &str,
    ) {
        let publisher = server_b.publisher();
        let mut publishing = std::pin::pin!(publisher.publish(
            TrackNamespace::from(["ns"]),
            track.into(),
            PublishOption::default(),
        ));
        let SessionEvent::Publish(handler) = send_without_waiting(&mut publishing, client).await
        else {
            panic!("expected PUBLISH from B");
        };
        handler
            .ok(128, FilterType::LargestObject, true)
            .await
            .unwrap();
        within(publishing).await.unwrap();
        // draft-23 carries the filter of PUBLISH_OK in a REQUEST_UPDATE after it.
        if version == Version::Draft23 {
            loop {
                match next_event(server_b).await {
                    SessionEvent::SubscribeUpdate(update) => {
                        update.ok(None);
                        break;
                    }
                    // Of requests the move cancelled before.
                    SessionEvent::Unsubscribe(_) => {}
                    other => panic!("expected the REQUEST_UPDATE after PUBLISH_OK, got {other:?}"),
                }
            }
        }
    }

    async fn publish_is_declined(server_b: &Session) {
        let published = within(server_b.publisher().publish(
            TrackNamespace::from(["ns"]),
            "track".into(),
            PublishOption::default(),
        ))
        .await;
        match published {
            Err(RequestFailure::Rejected { reason, .. }) => {
                assert_eq!(reason, "duplicate subscription");
            }
            // How draft-23 reads the same answer (§3.1).
            Err(RequestFailure::DuplicateSubscription) => {}
            other => panic!("expected a duplicate refusal, got {:?}", other.map(drop)),
        }
    }

    /// Completes a move that carried no subscription: the first SUBSCRIBE B
    /// gets is the one made after it.
    async fn assert_nothing_was_resubscribed(client: &Session, server_b: &Session) {
        assert!(within(client.moved_past(0)).await);
        let mut subscriber = client.subscriber();
        let mut subscribing = std::pin::pin!(subscriber.subscribe(
            TrackNamespace::from(["ns"]),
            "after".into(),
            SubscribeOption::default(),
        ));
        let event = send_without_waiting(&mut subscribing, server_b).await;
        let SessionEvent::Subscribe(handler) = event else {
            panic!("expected SUBSCRIBE, got {event:?}");
        };
        assert_eq!(handler.track_name, "after");
    }

    #[tokio::test]
    async fn a_publish_crossing_a_carried_subscribe_is_declined() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-publish-crossing", Hop::within(version)).await;
            announce_mine(&client, &server_a).await;
            let (subscription, _serving_a, _served_a) = subscribe(&client, &server_a).await;
            let (server_b, announced_b) = hold_move(server_b, &server_a).await;

            // Act / Assert: B PUBLISHes the track before the carried SUBSCRIBE reaches it
            publish_is_declined(&server_b).await;

            // Assert: the SUBSCRIBE delivers the track
            within(announced_b.ok()).await.unwrap();
            let (serving_b, _, _served_b) = serve_subscribe(&server_b).await;
            assert!(within(client.moved_past(0)).await);
            within(server_a.close()).await;
            TrackWriter::new(serving_b, 0)
                .write_group(Bytes::from_static(b"on b"))
                .await
                .unwrap();
            assert_eq!(
                next_group_payload(&client, &subscription).await,
                Bytes::from_static(b"on b"),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_publish_of_a_finished_range_reaches_the_application_during_a_move() {
        for version in DRAFTS {
            // Arrange: the range's end group has started on A, so B gets no SUBSCRIBE for it
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-publish-range", Hop::within(version)).await;
            announce_mine(&client, &server_a).await;
            let (subscription, sender_a, _served_a) =
                subscribe_with(&client, &server_a, absolute_range(1, 1)).await;
            let mut group = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
            let (server_b, announced_b) = hold_move(server_b, &server_a).await;

            // Act / Assert
            publish_reaches_application(&server_b, &client, version, "track").await;
            within(announced_b.ok()).await.unwrap();
            assert_nothing_was_resubscribed(&client, &server_b).await;
        }
    }

    #[tokio::test]
    async fn a_publish_of_a_track_the_old_server_ended_during_a_move_reaches_the_application() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-publish-ended", Hop::within(version)).await;
            announce_mine(&client, &server_a).await;
            let (_subscription, _sender_a, served_a) = subscribe(&client, &server_a).await;
            let (server_b, announced_b) = hold_move(server_b, &server_a).await;
            server_a
                .publisher()
                .publish_done(&served_a, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let event = next_event(&client).await;
            assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");

            // Act / Assert
            publish_reaches_application(&server_b, &client, version, "track").await;
            within(announced_b.ok()).await.unwrap();
            assert_nothing_was_resubscribed(&client, &server_b).await;
        }
    }

    #[tokio::test]
    async fn a_track_the_old_server_ends_while_the_new_one_answers_is_unsubscribed_there() {
        for version in DRAFTS {
            // Arrange: B holds the carried SUBSCRIBE unanswered
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-ended-answering", Hop::within(version)).await;
            let (_subscription, _sender_a, served_a) = subscribe(&client, &server_a).await;
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::Subscribe(carried) = next_event(&server_b).await else {
                panic!("expected the carried SUBSCRIBE");
            };
            server_a
                .publisher()
                .publish_done(&served_a, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            let event = next_event(&client).await;
            assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");

            // Act
            carried.ok(0, ContentExists::False).await.unwrap();

            // Assert
            let event = next_event(&server_b).await;
            assert!(
                matches!(event, SessionEvent::Unsubscribe(_)),
                "{version:?}: {event:?}"
            );
        }
    }

    /// A session following GOAWAY whose connections are in memory, so that a
    /// paused clock drives it.
    async fn in_memory_migration(version: Version) -> (Session, Session, Arc<ScriptedEndpoint>) {
        in_memory_migration_over(version, |transport| transport).await
    }

    /// `in_memory_migration` over the client transport `wrap` makes.
    async fn in_memory_migration_over(
        version: Version,
        wrap: impl FnOnce(BoxedConnection) -> BoxedConnection,
    ) -> (Session, Session, Arc<ScriptedEndpoint>) {
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (transport, server_transport) = in_memory_transports(version, |inner| inner).await;
        let transport = wrap(transport);
        let ((control, control_receiver), server_a) =
            within(connect_in_memory(&transport, server_transport, version)).await;
        let connection =
            Connection::new(transport, control, false, Lineage::first(true), to_router);
        let (event_sender, event_receiver) = session_events::channel();
        let client = Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            Some(Follow {
                reconnect: endpoint.clone(),
                url: "moqt://localhost".to_string(),
                connection_events,
            }),
            None,
            Span::current(),
        );
        (client, server_a, endpoint)
    }

    /// Sends the in-memory client to another connection.
    async fn go_to_next_server(
        server_a: &Session,
        endpoint: &ScriptedEndpoint,
        version: Version,
    ) -> Session {
        server_a
            .go_away("moqt://localhost".to_string())
            .await
            .unwrap();
        let attempt = endpoint.attempt().await;
        let (connection, control_receiver, server_b) =
            in_memory_connection(version, |inner| inner, attempt.lineage, attempt.to_router).await;
        assert!(
            attempt
                .answer
                .send(Ok((connection, control_receiver)))
                .is_ok()
        );
        server_b
    }

    #[tokio::test(start_paused = true)]
    async fn a_publish_reaches_the_application_once_that_tracks_subscribe_is_given_up() {
        for version in DRAFTS {
            // Arrange: B refuses `x` until it is given up and leaves `y` unanswered
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            let mut kept = Vec::new();
            for track in ["x", "y"] {
                kept.push(subscribe_track(&client, &server_a, track).await);
            }
            let server_b = go_to_next_server(&server_a, &endpoint, version).await;
            let mut unanswered = None;
            let publisher = server_b.publisher();

            // Act: B PUBLISHes `x` whenever it has had no SUBSCRIBE for a while
            let accepted = tokio::time::timeout(MIGRATION_TIMEOUT * 2, async {
                loop {
                    match tokio::time::timeout(RETRY_INTERVAL * 2, server_b.receive_event()).await {
                        Ok(Ok(SessionEvent::Subscribe(handler))) if handler.track_name == "x" => {
                            handler
                                .error(RequestErrorCode::TrackDoesNotExist, String::new())
                                .await
                                .unwrap();
                        }
                        Ok(Ok(SessionEvent::Subscribe(handler))) => unanswered = Some(handler),
                        Ok(event) => panic!("unexpected event on B: {event:?}"),
                        Err(_) => {
                            let mut publishing = std::pin::pin!(publisher.publish(
                                TrackNamespace::from(["ns"]),
                                "x".into(),
                                PublishOption::default(),
                            ));
                            tokio::select! {
                                _ = &mut publishing => {}
                                event = client.receive_event() => {
                                    let SessionEvent::Publish(handler) = event.unwrap() else {
                                        panic!("expected PUBLISH from B");
                                    };
                                    handler
                                        .ok(128, FilterType::LargestObject, true)
                                        .await
                                        .unwrap();
                                    publishing.await.unwrap();
                                    break;
                                }
                            }
                        }
                    }
                }
            })
            .await;

            // Assert: the move still waits for `y`
            assert!(accepted.is_ok(), "{version:?}");
            assert!(client.moved_past(0).now_or_never().is_none(), "{version:?}");
            unanswered
                .unwrap()
                .ok(0, ContentExists::False)
                .await
                .unwrap();
            assert!(within(client.moved_past(0)).await);
        }
    }

    /// A limit: the PUBLISH is refused before B's answer to the SUBSCRIBE is
    /// known, and is not held for it.
    #[tokio::test(start_paused = true)]
    async fn a_publish_crossing_a_subscribe_the_new_server_never_accepts_is_declined() {
        for version in DRAFTS {
            // Arrange
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            announce_mine(&client, &server_a).await;
            let _subscription = subscribe(&client, &server_a).await;
            let server_b = go_to_next_server(&server_a, &endpoint, version).await;
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };

            // Act / Assert
            publish_is_declined(&server_b).await;
            within(announced_b.ok()).await.unwrap();
            let refusing = async {
                loop {
                    if let SessionEvent::Subscribe(handler) =
                        server_b.receive_event().await.unwrap()
                    {
                        handler
                            .error(RequestErrorCode::Unauthorized, String::new())
                            .await
                            .unwrap();
                    }
                }
            };

            // Assert: the subscription ends with A
            let ended = tokio::select! {
                () = refusing => unreachable!(),
                ended = tokio::time::timeout(MIGRATION_TIMEOUT * 2, client.receive_event()) => ended,
            };
            assert!(
                matches!(ended, Ok(Ok(SessionEvent::PublishDone(_)))),
                "{version:?}: {ended:?}"
            );
        }
    }

    async fn subscribe_track(
        client: &Session,
        server: &Session,
        track: &str,
    ) -> (
        Subscription,
        (StreamDataSenderFactory, FilterType, Subscription),
    ) {
        let mut subscriber = client.subscriber();
        let (subscription, served) = tokio::join!(
            subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                track.into(),
                SubscribeOption::default()
            ),
            serve_subscribe(server)
        );
        (subscription.unwrap(), served)
    }

    /// A ends `served` with `stream_count` streams, and the application is told.
    async fn end_on_old_server(
        client: &Session,
        server_a: &Session,
        served: &Subscription,
        stream_count: u64,
    ) {
        server_a
            .publisher()
            .publish_done(
                served,
                PublishDoneCode::TrackEnded,
                stream_count,
                String::new(),
            )
            .await
            .unwrap();
        let event = next_event(client).await;
        assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");
    }

    /// The one stream PUBLISH_DONE counted arrives on A once the move is
    /// done, and A is then closed without waiting out the grace period.
    async fn assert_counted_stream_arrives_after_the_move(
        client: &Session,
        server_a: &Session,
        subscription: &Subscription,
        sender_a: StreamDataSenderFactory,
    ) {
        TrackWriter::new(sender_a, 0)
            .write_group(Bytes::from_static(b"late"))
            .await
            .unwrap();
        assert_eq!(
            next_group_payload(client, subscription).await,
            Bytes::from_static(b"late")
        );
        within(server_a.closed()).await;
    }

    #[tokio::test]
    async fn a_counted_stream_arrives_after_a_move_that_sent_no_subscribe() {
        for version in DRAFTS {
            // Arrange: A ends the track before the move reaches its SUBSCRIBE
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-late-unsent", Hop::within(version)).await;
            announce_mine(&client, &server_a).await;
            let (subscription, sender_a, served_a) = subscribe(&client, &server_a).await;
            let (server_b, announced_b) = hold_move(server_b, &server_a).await;
            end_on_old_server(&client, &server_a, &served_a, 1).await;

            // Act
            within(announced_b.ok()).await.unwrap();
            assert!(within(client.moved_past(0)).await);

            // Assert
            assert_counted_stream_arrives_after_the_move(
                &client,
                &server_a,
                &subscription,
                sender_a,
            )
            .await;
            drop(server_b);
        }
    }

    #[tokio::test]
    async fn a_counted_stream_arrives_after_a_move_whose_subscribe_was_unanswered() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-late-unanswered", Hop::within(version)).await;
            let (subscription, sender_a, served_a) = subscribe(&client, &server_a).await;
            let server_b = server_b.named_by(&server_a).await;
            let SessionEvent::Subscribe(_unanswered) = next_event(&server_b).await else {
                panic!("expected the carried SUBSCRIBE");
            };

            // Act
            end_on_old_server(&client, &server_a, &served_a, 1).await;
            assert!(within(client.moved_past(0)).await);

            // Assert
            assert_counted_stream_arrives_after_the_move(
                &client,
                &server_a,
                &subscription,
                sender_a,
            )
            .await;
        }
    }

    /// Releases the held migration up to the step `stop` accepts, where it
    /// stays held.
    async fn release_until(client: &Session, stop: impl Fn(UpdateStep) -> bool) {
        within(async {
            loop {
                if let Some(&(task, step)) = client.context().update_steps.held().first() {
                    if stop(step) {
                        break;
                    }
                    client
                        .context()
                        .update_steps
                        .release(task.expect("the router is a task"));
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_track_the_old_server_ends_after_the_new_one_accepted_goes_on_there() {
        for version in DRAFTS {
            // Arrange: B accepted the SUBSCRIBE and the move is held before its commit
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-ended-accepted", Hop::within(version)).await;
            let (subscription, _sender_a, served_a) = subscribe(&client, &server_a).await;
            client.context().update_steps.hold_all();
            let server_b = server_b.named_by(&server_a).await;
            release_until(&client, |step| {
                matches!(step, UpdateStep::MigrateRead { .. })
            })
            .await;
            let (task, _) = client.context().update_steps.held()[0];
            client.context().update_steps.release(task.unwrap());
            let (serving_b, _, _served_b) = serve_subscribe(&server_b).await;
            release_until(&client, |step| step == UpdateStep::MigrateResubscribed).await;

            // Act
            end_on_old_server(&client, &server_a, &served_a, 0).await;
            client.context().update_steps.pass();
            assert!(within(client.moved_past(0)).await);

            // Assert
            TrackWriter::new(serving_b, 0)
                .write_group(Bytes::from_static(b"on b"))
                .await
                .unwrap();
            assert_eq!(
                next_group_payload(&client, &subscription).await,
                Bytes::from_static(b"on b"),
                "{version:?}"
            );
        }
    }

    /// The answer and PUBLISH_DONE both wait when the move runs again.
    #[tokio::test]
    async fn a_track_the_old_server_ends_as_the_new_one_accepts_goes_on_there() {
        for version in DRAFTS {
            // Arrange
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            let (subscription, (_, _, served_a)) = subscribe_track(&client, &server_a, "x").await;
            let server_b = go_to_next_server(&server_a, &endpoint, version).await;
            let SessionEvent::Subscribe(carried) = next_event(&server_b).await else {
                panic!("expected the carried SUBSCRIBE");
            };

            // Act
            let track_alias = carried.ok(0, ContentExists::False).await.unwrap();
            server_a
                .publisher()
                .publish_done(&served_a, PublishDoneCode::TrackEnded, 0, String::new())
                .await
                .unwrap();
            assert!(within(client.moved_past(0)).await);

            // Assert
            let served_b = carried.into_subscription(track_alias);
            TrackWriter::new(server_b.publisher().create_stream(&served_b), 0)
                .write_group(Bytes::from_static(b"on b"))
                .await
                .unwrap();
            assert_eq!(
                next_group_payload(&client, &subscription).await,
                Bytes::from_static(b"on b"),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_old_server_ending_many_tracks_keeps_the_new_connection_open() {
        // More than the requests draft-14 leaves unanswered before it closes.
        const TRACKS: usize = 101;
        for version in DRAFTS {
            // Arrange: B answers no SUBSCRIBE
            let (client, server_a, endpoint) = in_memory_migration(version).await;
            let mut tracks = Vec::new();
            for track in 0..TRACKS {
                tracks.push(subscribe_track(&client, &server_a, &track.to_string()).await);
            }
            let server_b = go_to_next_server(&server_a, &endpoint, version).await;
            let mut unanswered = Vec::new();
            for _ in 0..TRACKS {
                unanswered.push(next_event(&server_b).await);
            }

            // Act
            for (_, (_, _, served)) in &tracks {
                end_on_old_server(&client, &server_a, served, 0).await;
            }
            assert!(within(client.moved_past(0)).await, "{version:?}");

            // Assert
            publish_reaches_application(&server_b, &client, version, "another").await;
        }
    }

    #[tokio::test]
    async fn a_track_the_old_server_ends_is_not_subscribed_again_on_the_new_one() {
        for version in DRAFTS {
            // Arrange: B answers neither `x` nor `y`
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-ended-refused", Hop::within(version)).await;
            let (_x, (_, _, served_x)) = subscribe_track(&client, &server_a, "x").await;
            let _y = subscribe_track(&client, &server_a, "y").await;
            let server_b = server_b.named_by(&server_a).await;
            let (mut x, mut y) = (None, None);
            for _ in 0..2 {
                let SessionEvent::Subscribe(handler) = next_event(&server_b).await else {
                    panic!("expected the carried SUBSCRIBEs");
                };
                match handler.track_name == "x" {
                    true => x = Some(handler),
                    false => y = Some(handler),
                }
            }
            end_on_old_server(&client, &server_a, &served_x, 0).await;

            // Act: draft-18 and later reset the request; draft-14 has B answer it first
            if version != Version::Draft14 {
                let event = next_event(&server_b).await;
                assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");
            } else {
                x.unwrap()
                    .error(RequestErrorCode::TrackDoesNotExist, String::new())
                    .await
                    .unwrap();
            }

            // Assert: B may PUBLISH `x` while the move still waits for `y`
            publish_reaches_application(&server_b, &client, version, "x").await;
            y.unwrap().ok(0, ContentExists::False).await.unwrap();
            assert_nothing_was_resubscribed(&client, &server_b).await;
        }
    }

    #[tokio::test]
    async fn a_publish_of_a_track_ended_while_a_move_waited_to_start_reaches_the_application() {
        for version in DRAFTS {
            // Arrange: A ends the track while the move holds the carried lock,
            // before the move reserves the tracks it will SUBSCRIBE
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-ended-waiting", Hop::within(version)).await;
            announce_mine(&client, &server_a).await;
            let (_subscription, _sender_a, served_a) = subscribe(&client, &server_a).await;
            client.context().update_steps.hold_all();
            let server_b = server_b.named_by(&server_a).await;
            release_until(&client, |step| step == UpdateStep::MigrateAcquire).await;
            end_on_old_server(&client, &server_a, &served_a, 0).await;

            // Act
            client.context().update_steps.pass();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };

            // Assert
            publish_reaches_application(&server_b, &client, version, "track").await;
            within(announced_b.ok()).await.unwrap();
            assert_nothing_was_resubscribed(&client, &server_b).await;
        }
    }

    #[tokio::test]
    async fn a_subscribe_crossing_a_carried_publish_is_served_on_draft23() {
        for publish_sent in [false, true] {
            // Arrange: the client publishes a track and moves to B.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                &format!("migration-subscribe-crossing-{publish_sent}"),
                Hop::within(Version::Draft23),
            )
            .await;
            let (published, _accepted) = publish(&client, &server_a).await;
            let (server_b, announced_b) = hold_move(server_b, &server_a).await;
            let mut announced_b = Some(announced_b);
            let mut carried_publish = None;
            if publish_sent {
                within(announced_b.take().unwrap().ok()).await.unwrap();
                let SessionEvent::Publish(handler) = next_event(&server_b).await else {
                    panic!("expected carried PUBLISH");
                };
                // B SUBSCRIBEs as if it had not read the PUBLISH.
                server_b
                    .context()
                    .connection()
                    .control
                    .forget_track_subscriptions();
                carried_publish = Some(handler);
            }

            // Act: unsent, the PUBLISH becomes due after the SUBSCRIBE is
            // accepted.
            let mut subscriber_b = server_b.subscriber();
            let (subscribed, served) = within(async {
                tokio::join!(
                    subscriber_b.subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    ),
                    async {
                        let handler = next_subscribe(&client).await;
                        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                        handler.into_subscription(track_alias)
                    }
                )
            })
            .await;
            match carried_publish {
                // B declines it as it does a PUBLISH that crossed its SUBSCRIBE.
                Some(handler) => refuse_duplicate(SessionEvent::Publish(handler)).await,
                None => within(announced_b.take().unwrap().ok()).await.unwrap(),
            }
            assert!(within(client.moved_past(0)).await);
            within(server_a.close()).await;

            // Assert: the SUBSCRIBE delivers the track, and the publication
            // ends with the old connection
            let subscribed = subscribed.unwrap_or_else(|error| panic!("{publish_sent}: {error:?}"));
            expect_unsubscribed(&client, published.request_id()).await;
            let mut writer = TrackWriter::new(client.publisher().create_stream(&served), 0);
            writer
                .write_group(Bytes::from_static(b"on b"))
                .await
                .unwrap();
            assert_eq!(
                next_group_payload(&server_b, &subscribed).await,
                Bytes::from_static(b"on b"),
                "{publish_sent}"
            );
        }
    }

    #[tokio::test]
    async fn a_carried_publish_serves_a_track_whose_crossing_subscribe_the_application_rejected() {
        // Arrange: the client publishes a track and moves to B.
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-subscribe-rejected",
            Hop::within(Version::Draft23),
        )
        .await;
        let (published, _accepted) = publish(&client, &server_a).await;
        let (server_b, announced_b) = hold_move(server_b, &server_a).await;

        // Act: the application rejects B's SUBSCRIBE before the PUBLISH is due.
        let mut subscriber_b = server_b.subscriber();
        let (subscribed, ()) = within(async {
            tokio::join!(
                subscriber_b.subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                ),
                async {
                    next_subscribe(&client)
                        .await
                        .error(RequestErrorCode::InternalError, String::new())
                        .await
                        .unwrap();
                }
            )
        })
        .await;
        within(announced_b.ok()).await.unwrap();
        let accepted_b = accept_publish(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        within(server_a.close()).await;

        // Assert: the PUBLISH delivers the track
        assert!(subscribed.is_err());
        let mut writer = TrackWriter::new(client.publisher().create_stream(&published), 0);
        writer
            .write_group(Bytes::from_static(b"on b"))
            .await
            .unwrap();
        assert_eq!(
            next_group_payload(&server_b, &accepted_b).await,
            Bytes::from_static(b"on b")
        );
    }

    #[tokio::test]
    async fn a_publication_stays_on_the_old_server_when_the_move_fails_after_a_crossing_subscribe()
    {
        // Arrange: the client publishes a track, moves to B and serves B's
        // SUBSCRIBE before the PUBLISH is due.
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-subscribe-then-failed",
            Hop::within(Version::Draft23),
        )
        .await;
        let (published, accepted_a) = publish(&client, &server_a).await;
        let (server_b, announced_b) = hold_move(server_b, &server_a).await;
        let mut subscriber_b = server_b.subscriber();
        let (subscribed, served) = within(async {
            tokio::join!(
                subscriber_b.subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default(),
                ),
                async {
                    let handler = next_subscribe(&client).await;
                    let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                    handler.into_subscription(track_alias)
                }
            )
        })
        .await;
        subscribed.unwrap();

        // Act: B refuses the PUBLISH_NAMESPACE until the attempt gives up.
        let refusing = async {
            let mut announced_b = announced_b;
            loop {
                let _ = announced_b
                    .error(RequestErrorCode::InternalError, String::new())
                    .await;
                announced_b = match server_b.receive_event().await {
                    Ok(SessionEvent::PublishNamespace(again)) => again,
                    _ => std::future::pending().await,
                };
            }
        };
        tokio::select! {
            () = refusing => unreachable!("refusing never ends"),
            () = expect_unsubscribed(&client, served.request_id()) => {}
        }

        // Assert: the publication still delivers the track on the old server
        let mut writer = TrackWriter::new(client.publisher().create_stream(&published), 0);
        writer
            .write_group(Bytes::from_static(b"on a"))
            .await
            .unwrap();
        assert_eq!(
            next_group_payload(&server_a, &accepted_a).await,
            Bytes::from_static(b"on a")
        );
    }

    #[tokio::test]
    async fn a_publish_the_new_server_rejected_ends_when_the_old_server_closes() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-publish-rejected", Hop::within(version)).await;
            let (published, _) = publish(&client, &server_a).await;
            let server_b = server_b.named_by(&server_a).await;
            accept_namespace(&server_b).await;
            let SessionEvent::Publish(handler) = next_event(&server_b).await else {
                panic!("expected PUBLISH from the client");
            };
            handler
                .error(RequestErrorCode::InternalError, String::new())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Act
            server_a.close_with_error(TerminationErrorCode::NoError, "");
            let event = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.receive_event()).await;

            // Assert: the track has no subscriber left, and no later migration sends its PUBLISH
            let Ok(Ok(SessionEvent::Unsubscribe(handler))) = event else {
                panic!("expected UNSUBSCRIBE, got {event:?}");
            };
            assert_eq!(handler.subscribe_id(), published.request_id());
            assert!(
                !client
                    .context()
                    .has_publish_subscription(LogicalId::new(published.request_id()))
            );
        }
    }

    async fn hold_go_away_at_the_resubscribe(
        client: &Session,
        server_a: &Session,
        server_b: NextServer,
    ) -> (Session, SubscribeHandler) {
        subscribe(client, server_a).await;
        let server_b = server_b.named_by(server_a).await;
        let SessionEvent::Subscribe(handler) = next_event(&server_b).await else {
            panic!("expected the SUBSCRIBE sent again");
        };
        (server_b, handler)
    }

    #[tokio::test]
    async fn a_violation_of_the_connection_being_left_is_reported_when_the_move_ends_first() {
        for version in DRAFTS {
            // Arrange: WebTransport has closed only once the peer answers, and
            // the old server answers late
            let (port_a, accept_a) = spawn_server("migration-violation-a", version);
            let (port, accept) = spawn_server("migration-violation-b", version);
            let slow = slow_udp_path(port_a, Duration::from_millis(200)).await;
            let endpoint = client_with_config(following_go_away(), version);
            let url = format!("https://127.0.0.1:{}/moq", slow.port);
            let client = within(async { endpoint.connect(&url).await?.await })
                .await
                .unwrap();
            let server_a = accept_a.await.unwrap();
            let server_b = NextServer { port, accept };
            let (server_b, resubscribe) =
                hold_go_away_at_the_resubscribe(&client, &server_a, server_b).await;

            // Act
            client.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
            resubscribe.ok(0, ContentExists::False).await.unwrap();

            // Assert
            let first = next_event(&client).await;
            assert!(
                matches!(first, SessionEvent::ProtocolViolation()),
                "{version:?}: {first:?}"
            );
            let second = next_event(&client).await;
            assert!(
                matches!(second, SessionEvent::Disconnected()),
                "{version:?}: {second:?}"
            );
            assert_eq!(within(server_b.closed()).await.code, Some(0));
        }
    }

    #[tokio::test]
    async fn a_violation_reported_before_the_move_ends_is_not_reported_again() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-violation-once", Hop::within(version)).await;
            let (_server_b, resubscribe) =
                hold_go_away_at_the_resubscribe(&client, &server_a, server_b).await;
            client.close_with_error(TerminationErrorCode::ProtocolViolation, "bad peer");
            let first = next_event(&client).await;

            // Act
            resubscribe.ok(0, ContentExists::False).await.unwrap();

            // Assert
            assert!(
                matches!(first, SessionEvent::ProtocolViolation()),
                "{version:?}: {first:?}"
            );
            let second = next_event(&client).await;
            assert!(
                matches!(second, SessionEvent::Disconnected()),
                "{version:?}: {second:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_closed_while_it_moves_closes_the_new_connection_too() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-closed-while-moving", Hop::within(version)).await;
            let (server_b, resubscribe) =
                hold_go_away_at_the_resubscribe(&client, &server_a, server_b).await;

            // Act
            client.close_with_error(TerminationErrorCode::NoError, "");
            within(server_a.closed()).await;
            resubscribe.ok(0, ContentExists::False).await.unwrap();
            let new_closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_b.closed()).await;
            let session_closed = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed()).await;

            // Assert
            assert!(new_closed.is_ok(), "the new connection must close");
            assert!(session_closed.is_ok(), "the session must end");
        }
    }

    #[tokio::test]
    async fn a_subscription_served_on_a_server_that_closes_while_the_session_moves_ends() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-served-closed-while-moving", Hop::within(version))
                .await;
            let mut subscriber_a = server_a.subscriber();
            let (_, (_, _, served)) = tokio::join!(
                subscriber_a.subscribe(
                    TrackNamespace::from(["ns"]),
                    "served".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe(&client)
            );
            let (_server_b, resubscribe) =
                hold_go_away_at_the_resubscribe(&client, &server_a, server_b).await;

            // Act
            server_a.close_with_error(TerminationErrorCode::NoError, "");
            tokio::time::sleep(Duration::from_millis(100)).await;
            resubscribe.ok(0, ContentExists::False).await.unwrap();
            let event = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.receive_event()).await;

            // Assert
            let Ok(Ok(SessionEvent::Unsubscribe(handler))) = event else {
                panic!("expected UNSUBSCRIBE, got {event:?}");
            };
            assert_eq!(handler.subscribe_id(), served.request_id());
        }
    }

    #[tokio::test]
    async fn a_subscription_the_new_server_refuses_at_first_moves_when_sent_again() {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(
            "migration-refused-then-served",
            Hop::within(Version::Draft14),
        )
        .await;
        let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
        let mut group_1_a = open_subgroup(&sender_a, 1).await;
        send_payload(&mut group_1_a, b"a1-0").await;
        group_1_a.sender.close().await.unwrap();
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
        let server_b = server_b.named_by(&server_a).await;

        // Act: B refuses the first SUBSCRIBE, as before its publisher arrives, and serves the next
        let SessionEvent::Subscribe(refused) = next_event(&server_b).await else {
            panic!("expected SUBSCRIBE on B");
        };
        refused
            .error(RequestErrorCode::TrackDoesNotExist, "not yet".to_string())
            .await
            .unwrap();
        let (sender_b, _, _) = serve_subscribe(&server_b).await;
        let mut group_2_b = open_subgroup(&sender_b, 2).await;
        send_payload(&mut group_2_b, b"b2-0").await;
        let delivered = next_payload(&mut reader).await;

        // Assert
        assert_eq!(delivered, payload(2, b"b2-0"));
        assert!(within(client.moved_past(0)).await);
    }

    #[tokio::test]
    async fn a_subscription_the_new_server_refuses_ends_like_publish_done_with_the_old_server() {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect("migration-refused-stays", Hop::within(Version::Draft14)).await;
        let (subscription, _, _) = subscribe(&client, &server_a).await;
        let mut reader = subscribed_track_reader(&client, &subscription).await;
        let server_b = server_b.named_by(&server_a).await;
        let refuse = tokio::spawn(async move {
            while let Ok(SessionEvent::Subscribe(handler)) = server_b.receive_event().await {
                let _ = handler
                    .error(RequestErrorCode::InternalError, String::new())
                    .await;
            }
        });

        // Act
        let moved =
            tokio::time::timeout(MIGRATION_TIMEOUT + HANDSHAKE_TIMEOUT, client.moved_past(0)).await;
        let event = next_event(&client).await;
        let read = within(reader.next_object()).await;
        let ended = within(subscription.done()).await;

        // Assert
        assert_eq!(moved, Ok(true));
        let SessionEvent::PublishDone(done) = event else {
            panic!("expected PUBLISH_DONE, got {event:?}");
        };
        assert_eq!(done.request_id(), subscription.request_id());
        assert_eq!(
            ended.map(|ended| ended.status_code()),
            Some(PublishDoneCode::GoingAway)
        );
        assert!(matches!(read, Ok(None)), "the track must end, got {read:?}");
        refuse.abort();
    }

    #[tokio::test]
    async fn closing_a_session_that_still_serves_the_old_server_closes_both_connections() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-close-with-previous", Hop::within(version)).await;
            let mut subscriber_a = server_a.subscriber();
            let (_, _served) = tokio::join!(
                subscriber_a.subscribe(
                    TrackNamespace::from(["ns"]),
                    "served".into(),
                    SubscribeOption::default()
                ),
                serve_subscribe(&client)
            );
            let _server_b = server_b.named_by(&server_a).await;
            assert!(within(client.moved_past(0)).await);

            // Act
            let closed = tokio::time::timeout(DISCONNECT_TIMEOUT, client.close()).await;
            let previous_closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;

            // Assert
            assert!(closed.is_ok(), "Session::close must return");
            assert!(previous_closed.is_ok(), "the old connection must close");
        }
    }

    fn fetched_object(object_id: u64) -> Object {
        Object {
            location: Location {
                group_id: 1,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::from(format!("o{object_id}")),
            ends_group: false,
        }
    }

    async fn serve_fetch(server: &Session, end: Location) -> (Location, FetchDataSender) {
        let SessionEvent::Fetch(handler) = next_event(server).await else {
            panic!("expected FETCH");
        };
        let FetchParams::Standalone { start_location, .. } = handler.fetch.fetch_params else {
            panic!("expected a standalone FETCH");
        };
        handler.ok(false, end).await.unwrap();
        let sender = server
            .publisher()
            .create_fetch_stream(handler.request_id)
            .await
            .unwrap();
        (start_location, sender)
    }

    #[tokio::test]
    async fn retired_cancel_releases_only_the_unclaimed_fetch_on_the_old_connection() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("retired-fetch-cancel", Hop::within(version)).await;
            let end = location(1, 3);
            let mut subscriber = client.subscriber();
            let fetch = async |server: &Session| {
                let mut subscriber = client.subscriber();
                let (handle, (_, sender)) = tokio::join!(
                    subscriber.fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(1, 0),
                        end,
                        FetchOption::default(),
                    ),
                    serve_fetch(server, end)
                );
                (handle.unwrap(), sender)
            };
            let (old, _sender_a) = within(fetch(&server_a)).await;
            let old_id = LogicalId::new(old.request_id);
            let context = client.context();
            let wire = |id| context.connection_of(id).map(|(_, wire)| wire);
            let old_wire = wire(old_id).unwrap();
            let server_b = server_b.named_by(&server_a).await;
            assert!(within(client.moved_past(0)).await);
            let (new, sender_b) = within(fetch(&server_b)).await;
            assert_eq!(Some(old_wire), wire(LogicalId::new(new.request_id)));
            server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
            within(async {
                while wire(old_id).is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let retained = || {
                context
                    .fetch_receiver_map
                    .lock()
                    .unwrap()
                    .contains_key(&old_id)
            };
            assert!(retained());

            // Act
            subscriber.fetch_cancel(&old).await.unwrap();

            // Assert
            assert!(!retained());
            subscriber.fetch_cancel(&old).await.unwrap();
            sender_b.send_object(&fetched_object(0)).await.unwrap();
            let mut receiver = within(subscriber.accept_fetch_receiver(&new))
                .await
                .unwrap();
            assert!(matches!(
                within(receiver.receive()).await.unwrap(),
                Fetch::Object(_)
            ));
        }
    }

    async fn assert_continues_a_cut_off_fetch(name: &str, hop: Hop) {
        // Arrange
        let Migration {
            client,
            server_a,
            server_b,
        } = Migration::connect(name, hop).await;
        let end = location(1, 3);
        let mut subscriber = client.subscriber();
        let (handle, (_, sender_a)) = tokio::join!(
            subscriber.fetch(
                TrackNamespace::from(["ns"]),
                "track".into(),
                location(1, 0),
                end,
                FetchOption::default(),
            ),
            serve_fetch(&server_a, end)
        );
        let mut receiver = subscriber
            .accept_fetch_receiver(&handle.unwrap())
            .await
            .unwrap();
        for object_id in [0, 1] {
            sender_a
                .send_object(&fetched_object(object_id))
                .await
                .unwrap();
        }
        for _ in 0..2 {
            let fetched = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
            assert!(matches!(fetched.unwrap().unwrap(), Fetch::Object(_)));
        }
        let server_b = server_b.named_by(&server_a).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Act: A closes after delivering objects 0 and 1
        server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
        let rest = tokio::spawn(async move {
            let mut rest = Vec::new();
            loop {
                match receiver.receive().await {
                    Ok(Fetch::Object(object)) => rest.push(object.payload),
                    Ok(Fetch::UnknownRange { .. }) => {}
                    Ok(Fetch::End) => return Ok(rest),
                    Err(error) => return Err(error),
                }
            }
        });
        let (start_b, sender_b) = within(serve_fetch(&server_b, end)).await;
        sender_b.send_object(&fetched_object(2)).await.unwrap();
        sender_b.close().await.unwrap();
        let rest = within(rest).await.unwrap();

        // Assert: B is asked from the first object A did not deliver
        assert_eq!(start_b, location(1, 2));
        assert_eq!(rest.unwrap(), vec![Bytes::from("o2")]);
    }

    #[tokio::test]
    async fn a_fetch_cut_off_by_the_old_server_continues_on_the_new_one() {
        for version in DRAFTS {
            assert_continues_a_cut_off_fetch("session-migration-fetch", Hop::within(version)).await;
        }
    }

    #[tokio::test]
    async fn a_fetch_cut_off_by_a_draft18_server_continues_on_a_draft14_server() {
        assert_continues_a_cut_off_fetch("session-migration-fetch-18-14", DRAFT18_TO_DRAFT14).await;
    }

    #[tokio::test]
    async fn a_fetch_cut_off_by_a_draft14_server_continues_on_a_draft18_server() {
        assert_continues_a_cut_off_fetch("session-migration-fetch-14-18", DRAFT14_TO_DRAFT18).await;
    }

    #[tokio::test]
    async fn a_fetch_cut_off_after_its_last_object_is_not_sent_again() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-fetch-complete", Hop::within(version)).await;
            let end = location(1, 3);
            let mut subscriber = client.subscriber();
            let (handle, (_, sender_a)) = within(async {
                tokio::join!(
                    subscriber.fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(1, 0),
                        end,
                        FetchOption::default(),
                    ),
                    serve_fetch(&server_a, end)
                )
            })
            .await;
            let mut receiver = within(subscriber.accept_fetch_receiver(&handle.unwrap()))
                .await
                .unwrap();
            within(async {
                for object_id in [0, 1, 2] {
                    sender_a
                        .send_object(&fetched_object(object_id))
                        .await
                        .unwrap();
                }
            })
            .await;
            for _ in 0..3 {
                let fetched = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
                assert!(matches!(fetched.unwrap().unwrap(), Fetch::Object(_)));
            }
            let server_b = server_b.named_by(&server_a).await;
            within(client.moved_past(0)).await;

            // Act: A closes after delivering every object up to the end, without FIN
            server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
            let next = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;

            // Assert: the empty rest is not FETCHed on B
            assert!(
                matches!(next, Ok(Err(StreamReceiveError::Closed(_)))),
                "{version:?}: {next:?}"
            );
            let on_b = tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
            assert!(on_b.is_err(), "{version:?}: a FETCH arrived on B: {on_b:?}");
        }
    }

    #[tokio::test]
    async fn a_fetch_received_before_migration_is_answered_on_the_old_connection() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-fetch-answer", Hop::within(version)).await;
            let _kept = keep_old_connection_live(&server_a, &client).await;
            let end = location(0, 1);
            let mut fetcher = server_a.subscriber();
            let _fetch = tokio::spawn(async move {
                fetcher
                    .fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(0, 0),
                        end,
                        FetchOption::default(),
                    )
                    .await
            });
            let SessionEvent::Fetch(handler) = next_event(&client).await else {
                panic!("expected FETCH from the old server");
            };
            let _server_b = server_b.named_by(&server_a).await;
            within(client.moved_past(0)).await;

            // Act
            let answered = within(handler.ok(false, end)).await;
            let stream = within(client.publisher().create_fetch_stream(handler.request_id)).await;

            // Assert
            assert!(answered.is_ok(), "{version:?}: {answered:?}");
            if let Err(error) = stream {
                panic!("{version:?}: {error:?}");
            }
        }
    }

    async fn fill_timeout_sent_again(
        name: &str,
        fill_timeout: Duration,
        wait: Duration,
    ) -> (Option<Duration>, Duration) {
        let (port_a, accept_a) = spawn_server(&format!("{name}-a"), Version::Draft18);
        let (port_b, accept_b) = spawn_server(&format!("{name}-b"), Version::Draft18);
        let client = connect(port_a, Version::Draft18).await;
        let server_a = accept_a.await.unwrap();
        let end = location(1, 3);
        let mut subscriber = client.subscriber();
        let first_sent = std::time::Instant::now();
        let (handle, (_, _sender_a)) = tokio::join!(
            subscriber.fetch(
                TrackNamespace::from(["ns"]),
                "track".into(),
                location(1, 0),
                end,
                FetchOption {
                    fill_timeout: Some(fill_timeout),
                    ..FetchOption::default()
                },
            ),
            serve_fetch(&server_a, end)
        );
        let mut receiver = subscriber
            .accept_fetch_receiver(&handle.unwrap())
            .await
            .unwrap();
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        tokio::time::sleep(wait).await;
        server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
        let _rest = tokio::spawn(async move { while receiver.receive().await.is_ok() {} });
        let SessionEvent::Fetch(handler) = within(server_b.receive_event()).await.unwrap() else {
            panic!("expected FETCH on B");
        };
        (handler.fill_timeout(), first_sent.elapsed())
    }

    #[tokio::test]
    async fn a_fetch_sent_again_after_go_away_carries_the_fill_timeout_left() {
        // Arrange
        let fill_timeout = Duration::from_secs(10);
        let wait = Duration::from_millis(200);

        // Act
        let (sent_again, elapsed) =
            fill_timeout_sent_again("session-migration-fill-left", fill_timeout, wait).await;

        // Assert: draft-18 §10.2.5, the budget counts from the first FETCH, not from the second
        let sent_again = sent_again.expect("the FETCH sent again keeps a FILL_TIMEOUT");
        assert!(sent_again <= fill_timeout - wait, "{sent_again:?}");
        assert!(
            sent_again + Duration::from_millis(1) >= fill_timeout - elapsed,
            "{sent_again:?} after {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn a_fetch_sent_again_after_its_fill_timeout_ran_out_carries_zero() {
        // Act
        let (sent_again, _) = fill_timeout_sent_again(
            "session-migration-fill-spent",
            Duration::from_millis(50),
            Duration::from_millis(200),
        )
        .await;

        // Assert: draft-18 §10.2.5, nothing of the budget is left to wait
        assert_eq!(sent_again, Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn an_object_received_before_go_away_is_still_compared_after_it() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-ledger-a", version);
            let (port_b, accept_b) = spawn_server("session-migration-ledger-b", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;
            let mut group_1_a = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1_a, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            assert_eq!(next_payload(&mut reader).await, payload(1, b"a1-0"));
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let server_b = accept_b.await.unwrap();
            let _ = serve_subscribe(&server_b).await;
            within(async {
                while client.subscriber().session.connection().generation == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let end = location(1, 1);

            // Act: B answers a FETCH with object {1, 0} carrying another payload
            let mut subscriber = client.subscriber();
            let (handle, (_, sender_b)) = tokio::join!(
                subscriber.fetch(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    location(1, 0),
                    end,
                    FetchOption::default(),
                ),
                serve_fetch(&server_b, end)
            );
            sender_b.send_object(&fetched_object(0)).await.unwrap();
            let mut receiver = subscriber
                .accept_fetch_receiver(&handle.unwrap())
                .await
                .unwrap();
            let fetched = within(receiver.receive()).await;

            // Assert
            assert!(
                matches!(&fetched, Err(StreamReceiveError::MalformedTrack(
                    MalformedTrackError::ConflictingDuplicate { location: conflicting }
                )) if *conflicting == location(1, 0)),
                "{fetched:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_joining_fetch_after_go_away_asks_the_new_server_for_the_joined_range() {
        // Arrange
        let (port_a, accept_a) = spawn_native_server("session-migration-joining-a");
        let (port_b, accept_b) = spawn_native_server("session-migration-joining-b");
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        let largest = location(3, 2);
        let mut subscriber = client.subscriber();
        let (subscription, _) = tokio::join!(
            subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default()
            ),
            serve_subscribe_with_content(&server_a, ContentExists::True { location: largest })
        );
        let subscription = subscription.unwrap();
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        let (_, filter_b, _) = serve_subscribe(&server_b).await;
        within(async {
            while client.connection_generation() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        // Act
        let (handle, fetch_params) = tokio::join!(
            subscriber.fetch_relative_joining(&subscription, 0, FetchOption::default()),
            async {
                let SessionEvent::Fetch(handler) = next_event(&server_b).await else {
                    panic!("expected FETCH");
                };
                handler.ok(false, largest.end_after()).await.unwrap();
                handler.fetch.fetch_params
            }
        );

        // Assert: a Joining FETCH may not join B's Next Group Start subscription
        assert_eq!(filter_b, FilterType::NextGroupStart);
        handle.unwrap();
        assert_eq!(
            fetch_params,
            FetchParams::Standalone {
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                start_location: location(3, 0),
                end_location: largest.end_after(),
            }
        );
    }

    #[tokio::test]
    async fn a_go_away_to_an_unreachable_server_keeps_the_current_connection() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("session-migration-unreachable", version);
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (subscription, sender_a, _) = subscribe(&client, &server_a).await;

            // Act
            server_a
                .go_away("ftp://relay.invalid".to_string())
                .await
                .unwrap();
            let mut group_1 = open_subgroup(&sender_a, 1).await;
            send_payload(&mut group_1, b"a1-0").await;
            let mut reader = subscribed_track_reader(&client, &subscription).await;
            let object = next_payload(&mut reader).await;
            let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, client.closed()).await;
            server_a.close_with_error(TerminationErrorCode::GoawayTimeout, "drained");
            let close =
                tokio::time::timeout(RECONNECT_LIMIT + DISCONNECT_TIMEOUT, client.closed()).await;
            let event = tokio::time::timeout(DISCONNECT_TIMEOUT, client.receive_event()).await;

            // Assert
            assert_eq!(object, payload(1, b"a1-0"));
            assert!(still_open.is_err(), "the session must stay open");
            assert_eq!(close.expect("closed").code, Some(0x10));
            assert!(matches!(
                event.unwrap().unwrap(),
                SessionEvent::Disconnected()
            ));
        }
    }

    #[tokio::test]
    async fn a_go_away_target_that_refuses_is_tried_again_while_the_old_connection_lasts() {
        // Arrange
        let (port_a, accept_a) = spawn_server("migration-target-refuses-a", Version::Draft14);
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        subscribe(&client, &server_a).await;
        let target =
            RestartingServer::start(self_signed_server_config("migration-target-refuses-b")).await;
        target.endpoint.refuse_new_connections();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{}", target.config.port))
            .await
            .unwrap();
        let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, client.closed()).await;
        let mut target = target.restart().await;
        let (_, server_b) = next_session(&mut target.sessions).await;
        let (_, filter_type, _) = serve_subscribe(&server_b).await;
        let moved = within(client.moved_past(0)).await;

        // Assert
        assert!(still_open.is_err(), "the session must stay open");
        assert_eq!(filter_type, FilterType::NextGroupStart);
        assert!(moved);
    }

    async fn read_after_a_restart_in_place(
        name: &str,
        version: Version,
        code: TerminationErrorCode,
    ) -> (bool, (u64, Bytes)) {
        let mut server = RestartingServer::start(ServerConfig {
            versions: vec![version],
            ..self_signed_server_config(name)
        })
        .await;
        let client = connect(server.config.port, version).await;
        let (_, first) = next_session(&mut server.sessions).await;
        let (subscription, _, _) = subscribe(&client, &first).await;
        let mut reader = client.subscriber().track_reader(&subscription);
        server.endpoint.refuse_new_connections();
        first.go_away(String::new()).await.unwrap();
        let stayed_open = tokio::time::timeout(NO_EVENT_TIMEOUT, client.closed())
            .await
            .is_err();
        first.close_with_error(code, "restarting");
        drop(first);
        let mut server = server.restart().await;
        let (_, second) = next_session(&mut server.sessions).await;
        let (sender, _, _) = serve_subscribe(&second).await;
        let mut group_5 = open_subgroup(&sender, 5).await;
        send_payload(&mut group_5, b"b5-0").await;
        (stayed_open, next_payload(&mut reader).await)
    }

    #[tokio::test]
    async fn a_client_of_a_server_restarted_in_place_reads_from_it_after_goaway_timeout() {
        for version in DRAFTS {
            // Act
            let (stayed_open, delivered) = read_after_a_restart_in_place(
                "migration-restart-goaway-timeout",
                version,
                TerminationErrorCode::GoawayTimeout,
            )
            .await;

            // Assert
            assert!(
                stayed_open,
                "the session must stay open while the server refuses"
            );
            assert_eq!(delivered, payload(5, b"b5-0"));
        }
    }

    #[tokio::test]
    async fn a_close_with_no_error_after_go_away_reconnects() {
        // Act
        let (_, delivered) = read_after_a_restart_in_place(
            "migration-restart-no-error",
            Version::Draft18,
            TerminationErrorCode::NoError,
        )
        .await;

        // Assert
        assert_eq!(delivered, payload(5, b"b5-0"));
    }

    #[tokio::test]
    async fn go_away_asks_the_token_provider_again_for_the_new_server() {
        // Arrange
        let (port_a, accept_a) = spawn_native_server("session-migration-token-a");
        let (port_b, handshake_b) = spawn_native_server_handshake("session-migration-token-b");
        let calls = Arc::new(AtomicU64::new(0));
        let provider_calls = calls.clone();
        let endpoint = native_client_with_config(ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            authorization_token: Some(AuthorizationTokenSource::provider(move || {
                let call = provider_calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(format!("token-{call}")) }
            })),
            ..ClientConfig::default()
        });
        let _client = within(async {
            endpoint
                .connect(&format!("moqt://127.0.0.1:{port_a}"))
                .await?
                .await
        })
        .await
        .unwrap();
        let server_a = accept_a.await.unwrap();

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let handshake_b = within(handshake_b).await.unwrap();

        // Assert
        assert_eq!(
            handshake_b.authorization_tokens(),
            [AuthorizationToken::use_value_utf8("token-1")]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    type AcceptedSessions = mpsc::UnboundedReceiver<(Vec<AuthorizationToken>, Session)>;

    fn spawn_reconnectable_server(
        name: &str,
    ) -> (u16, AcceptedSessions, tokio::task::JoinHandle<()>) {
        spawn_reconnectable_server_for(name, Version::Draft14)
    }

    fn spawn_reconnectable_server_for(
        name: &str,
        version: Version,
    ) -> (u16, AcceptedSessions, tokio::task::JoinHandle<()>) {
        let (port, sessions, accept, _) = spawn_answering_server(name, version, Vec::new());
        (port, sessions, accept)
    }

    /// A server that answers its CLIENT_SETUPs in turn with `answers`,
    /// `None` accepting and `Some` refusing with that code, and accepts every
    /// one after them. Also returns the number it refused.
    fn spawn_answering_server(
        name: &str,
        version: Version,
        answers: Vec<Option<TerminationErrorCode>>,
    ) -> (
        u16,
        AcceptedSessions,
        tokio::task::JoinHandle<()>,
        Arc<AtomicU64>,
    ) {
        let server = Endpoint::<NATIVE>::create_server(&ServerConfig {
            versions: vec![version],
            ..self_signed_server_config(name)
        })
        .unwrap();
        let port = server.local_port().unwrap();
        let (sessions, accept, refused) = accept_sessions(Arc::new(server), answers);
        (port, sessions, accept, refused)
    }

    fn accept_sessions(
        server: Arc<Endpoint<NATIVE>>,
        answers: Vec<Option<TerminationErrorCode>>,
    ) -> (
        AcceptedSessions,
        tokio::task::JoinHandle<()>,
        Arc<AtomicU64>,
    ) {
        let refused = Arc::new(AtomicU64::new(0));
        let (session_sender, sessions) = mpsc::unbounded_channel();
        let accept = tokio::spawn({
            let refused = refused.clone();
            async move {
                let mut answers = answers.into_iter();
                while let Ok(accepting) = server.accept().await {
                    let Ok(handshake) = accepting.await else {
                        continue;
                    };
                    if let Some(code) = answers.next().flatten() {
                        refused.fetch_add(1, Ordering::SeqCst);
                        handshake.reject(code, "refused").await;
                        continue;
                    }
                    let tokens = handshake.authorization_tokens().to_vec();
                    if let Ok(session) = handshake.accept(&tracing::Span::current()).await {
                        let _ = session_sender.send((tokens, session));
                    }
                }
            }
        });
        (sessions, accept, refused)
    }

    struct RestartingServer {
        config: ServerConfig,
        endpoint: Arc<Endpoint<NATIVE>>,
        sessions: AcceptedSessions,
        accept: tokio::task::JoinHandle<()>,
    }

    impl RestartingServer {
        async fn start(config: ServerConfig) -> Self {
            let endpoint = within(async {
                loop {
                    if let Ok(endpoint) = Endpoint::<NATIVE>::create_server(&config) {
                        return Arc::new(endpoint);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let config = ServerConfig {
                port: endpoint.local_port().unwrap(),
                ..config
            };
            let (sessions, accept, _) = accept_sessions(endpoint.clone(), Vec::new());
            Self {
                config,
                endpoint,
                sessions,
                accept,
            }
        }

        async fn restart(self) -> Self {
            self.accept.abort();
            let _ = self.accept.await;
            within(self.endpoint.wait_idle()).await;
            drop(self.endpoint);
            Self::start(self.config).await
        }
    }

    fn numbered_tokens(calls: Arc<AtomicU64>) -> AuthorizationTokenSource {
        AuthorizationTokenSource::provider(move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(format!("token-{call}")) }
        })
    }

    async fn connect_with(port: u16, token: AuthorizationTokenSource) -> Session {
        connect_with_version(port, token, Version::Draft14).await
    }

    async fn connect_with_version(
        port: u16,
        token: AuthorizationTokenSource,
        version: Version,
    ) -> Session {
        let endpoint = native_client_with_config(ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            authorization_token: Some(token),
            versions: vec![version],
            ..ClientConfig::default()
        });
        within(async {
            endpoint
                .connect(&format!("moqt://127.0.0.1:{port}"))
                .await?
                .await
        })
        .await
        .unwrap()
    }

    async fn next_session(sessions: &mut AcceptedSessions) -> (Vec<AuthorizationToken>, Session) {
        within(sessions.recv()).await.unwrap()
    }

    #[tokio::test]
    async fn a_close_for_an_expired_token_reconnects_with_a_new_token_and_resubscribes() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-reconnect");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let (subscription, _, _) = subscribe(&client, &first).await;
        let mut reader = client.subscriber().track_reader(&subscription);

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let (tokens, second) = next_session(&mut sessions).await;
        let (sender, filter_type, _) = serve_subscribe(&second).await;
        let mut group_5 = open_subgroup(&sender, 5).await;
        send_payload(&mut group_5, b"b5-0").await;
        let delivered = next_payload(&mut reader).await;

        // Assert
        assert_eq!(tokens, [AuthorizationToken::use_value_utf8("token-2")]);
        assert_eq!(filter_type, FilterType::NextGroupStart);
        assert_eq!(delivered, payload(5, b"b5-0"));
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn transferred_bytes_keep_what_the_closed_connection_carried() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-transferred-bytes");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        subscribe(&client, &first).await;
        let before = client.transferred_bytes();

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let (_, second) = next_session(&mut sessions).await;
        serve_subscribe(&second).await;
        let moved = tokio::time::timeout(DISCONNECT_TIMEOUT, client.moved_past(0)).await;
        let after = client.transferred_bytes();
        let current = client.transport_stats();

        // Assert: the total holds the first connection's bytes on top of the current one's
        assert_eq!(moved, Ok(true));
        assert!(after.sent >= before.sent);
        assert!(after.sent > current.sent_bytes);
        assert!(after.received > current.received_bytes);
    }

    #[tokio::test]
    async fn a_close_for_an_expired_token_reconnects_with_the_token_a_refresh_stored() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-refreshed-token");
        let client = connect_with(port, "jwt".to_string().into()).await;
        let (_, first) = next_session(&mut sessions).await;
        client
            .authorization_token()
            .unwrap()
            .replace("refreshed".to_string());

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let (tokens, _second) = next_session(&mut sessions).await;

        // Assert
        assert_eq!(tokens, [AuthorizationToken::use_value_utf8("refreshed")]);
    }

    #[tokio::test]
    async fn a_close_for_an_expired_token_reconnects_with_the_provider_s_token_after_a_refresh() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-provider-refresh");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        client
            .authorization_token()
            .unwrap()
            .accepted("refreshed".to_string());

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let (tokens, _second) = next_session(&mut sessions).await;

        // Assert: the provider is still asked for the new connection, not the stored token
        assert_eq!(tokens, [AuthorizationToken::use_value_utf8("token-2")]);
    }

    #[tokio::test]
    async fn a_close_for_an_expired_token_ends_a_session_with_a_fixed_token() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-no-reconnect");
        let client = connect_with(port, "jwt".to_string().into()).await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed()).await;
        let reconnected = tokio::time::timeout(NO_EVENT_TIMEOUT, sessions.recv()).await;

        // Assert
        assert!(close.expect("session closed").code.is_some());
        assert!(reconnected.is_err(), "the session must not reconnect");
    }

    #[tokio::test]
    async fn a_close_for_an_expired_token_ends_a_session_whose_provider_repeats_the_token() {
        // Arrange: a token file nobody refreshed
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-same-token");
        let client = connect_with(
            port,
            AuthorizationTokenSource::provider(|| async { Ok("jwt".to_string()) }),
        )
        .await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed()).await;
        let reconnected = tokio::time::timeout(NO_EVENT_TIMEOUT, sessions.recv()).await;

        // Assert: the same token the server just refused would only be refused again
        assert!(close.expect("session closed").code.is_some());
        assert!(reconnected.is_err(), "the session must not reconnect");
    }

    #[tokio::test]
    async fn a_close_with_no_error_without_go_away_ends_the_session() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-no-error-close");
        let client = connect_with(port, "jwt".to_string().into()).await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        first.close_with_error(TerminationErrorCode::NoError, "");
        let close = tokio::time::timeout(DISCONNECT_TIMEOUT, client.closed()).await;
        let reconnected = tokio::time::timeout(NO_EVENT_TIMEOUT, sessions.recv()).await;

        // Assert
        assert_eq!(close.expect("session closed").code, Some(0));
        assert!(reconnected.is_err(), "the session must not reconnect");
    }

    #[tokio::test]
    async fn moved_past_the_first_connection_resolves_once_the_session_reconnects() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-moved-past");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        let (moved, _second) = tokio::time::timeout(RECONNECT_LIMIT, async {
            tokio::join!(client.moved_past(0), async {
                first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
                next_session(&mut sessions).await
            })
        })
        .await
        .unwrap();

        // Assert
        assert!(moved);
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn moved_past_is_false_once_the_session_ends_without_moving() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("session-not-moved");
        let client = connect_with(port, "jwt".to_string().into()).await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let moved = tokio::time::timeout(DISCONNECT_TIMEOUT, client.moved_past(0)).await;

        // Assert
        assert_eq!(moved, Ok(false));
    }

    #[tokio::test]
    async fn a_session_that_cannot_reconnect_ends_after_the_reconnect_limit() {
        // Arrange
        let (port, mut sessions, accept) = spawn_reconnectable_server("session-reconnect-limit");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        accept.abort();
        let _ = accept.await;

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let still_open = tokio::time::timeout(NO_EVENT_TIMEOUT, client.closed()).await;
        let close =
            tokio::time::timeout(RECONNECT_LIMIT + DISCONNECT_TIMEOUT, client.closed()).await;
        let event = tokio::time::timeout(DISCONNECT_TIMEOUT, client.receive_event()).await;

        // Assert
        assert!(
            still_open.is_err(),
            "the session must try to reconnect first"
        );
        assert!(
            close.is_ok(),
            "the session must end once reconnecting gives up"
        );
        assert!(matches!(
            event.unwrap().unwrap(),
            SessionEvent::Disconnected()
        ));
    }

    #[tokio::test]
    async fn a_reconnect_whose_token_is_refused_twice_ends_the_session() {
        // Arrange
        let token_refused = Some(TerminationErrorCode::Unauthorized);
        let (port, mut sessions, _accept, refused) = spawn_answering_server(
            "session-reconnect-token-refused",
            Version::Draft14,
            vec![None, token_refused, token_refused, token_refused],
        );
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;

        // Act
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let close =
            tokio::time::timeout(RECONNECT_LIMIT + DISCONNECT_TIMEOUT, client.closed()).await;

        // Assert: a refused token is replaced once, and its replacement's refusal ends the session
        assert!(close.is_ok(), "the session must end");
        assert_eq!(refused.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_go_away_target_that_refuses_the_setup_twice_is_tried_a_third_time() {
        // Arrange
        let (port_a, accept_a) = spawn_server("migration-setup-refused-a", Version::Draft14);
        let client = connect(port_a, Version::Draft14).await;
        let server_a = accept_a.await.unwrap();
        let setup_refused = Some(TerminationErrorCode::InternalError);
        let (port_b, _sessions_b, _accept_b, refused) = spawn_answering_server(
            "migration-setup-refused-b",
            Version::Draft14,
            vec![setup_refused, setup_refused],
        );

        // Act
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let moved = within(client.moved_past(0)).await;

        // Assert: refusals other than of the token do not count against the attempts
        assert!(moved);
        assert_eq!(refused.load(Ordering::SeqCst), 2);
    }

    async fn lose_after_request(first: Session, sessions: &mut AcceptedSessions) -> Session {
        let unanswered = next_event(&first).await;
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        drop(unanswered);
        let (_, second) = next_session(sessions).await;
        second
    }

    #[tokio::test]
    async fn a_subscribe_namespace_cut_off_by_a_lost_connection_is_sent_on_the_new_one() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("resend-namespace");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let subscriber = client.subscriber();

        // Act
        let (subscribed, (_second, prefix)) = tokio::time::timeout(RECONNECT_LIMIT, async {
            tokio::join!(
                subscriber.subscribe_namespace(
                    TrackNamespace::from(["room"]),
                    NamespaceInterest::NamespacesAndTracks
                ),
                async {
                    let second = lose_after_request(first, &mut sessions).await;
                    let SessionEvent::SubscribeNameSpace(handler) = next_event(&second).await
                    else {
                        panic!("expected SUBSCRIBE_NAMESPACE on the new connection");
                    };
                    handler.ok().await.unwrap();
                    let prefix = handler.track_namespace_prefix.clone();
                    (second, prefix)
                }
            )
        })
        .await
        .unwrap();

        // Assert
        assert!(subscribed.is_ok());
        assert_eq!(prefix, TrackNamespace::from(["room"]));
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn a_subscribe_cut_off_by_a_lost_connection_is_sent_on_the_new_one() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("resend-subscribe");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let mut subscriber = client.subscriber();

        // Act
        let (subscribed, _second) = tokio::time::timeout(RECONNECT_LIMIT, async {
            tokio::join!(
                subscriber.subscribe(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    SubscribeOption::default()
                ),
                async {
                    let second = lose_after_request(first, &mut sessions).await;
                    serve_subscribe(&second).await;
                    second
                }
            )
        })
        .await
        .unwrap();

        // Assert
        assert!(subscribed.is_ok());
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn a_publish_cut_off_by_a_lost_connection_is_sent_on_the_new_one() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("resend-publish");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let publisher = client.publisher();

        // Act
        let (published, _second) = tokio::time::timeout(RECONNECT_LIMIT, async {
            tokio::join!(
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default()
                ),
                async {
                    let second = lose_after_request(first, &mut sessions).await;
                    accept_publish(&second).await;
                    second
                }
            )
        })
        .await
        .unwrap();

        // Assert
        assert!(published.is_ok());
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn a_publish_namespace_cut_off_by_a_lost_connection_is_sent_on_the_new_one() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("resend-announce");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let publisher = client.publisher();

        // Act
        let (announced, (_second, namespace)) = tokio::time::timeout(RECONNECT_LIMIT, async {
            tokio::join!(
                publisher.publish_namespace(TrackNamespace::from(["room", "alice"])),
                async {
                    let second = lose_after_request(first, &mut sessions).await;
                    let SessionEvent::PublishNamespace(handler) = next_event(&second).await else {
                        panic!("expected PUBLISH_NAMESPACE on the new connection");
                    };
                    handler.ok().await.unwrap();
                    let namespace = handler.track_namespace.clone();
                    (second, namespace)
                }
            )
        })
        .await
        .unwrap();

        // Assert
        assert!(announced.is_ok());
        assert_eq!(namespace, TrackNamespace::from(["room", "alice"]));
        assert_eq!(client.connection_generation(), 1);
    }

    #[tokio::test]
    async fn a_request_cut_off_by_a_session_that_does_not_reconnect_fails() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("resend-no-reconnect");
        let client = connect_with(port, "jwt".to_string().into()).await;
        let (_, first) = next_session(&mut sessions).await;
        let subscriber = client.subscriber();

        // Act
        let (subscribed, _first) = tokio::time::timeout(DISCONNECT_TIMEOUT, async {
            tokio::join!(
                subscriber.subscribe_namespace(
                    TrackNamespace::from(["room"]),
                    NamespaceInterest::NamespacesAndTracks
                ),
                async {
                    let unanswered = next_event(&first).await;
                    first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
                    (unanswered, first)
                }
            )
        })
        .await
        .unwrap();

        // Assert
        assert!(matches!(subscribed, Err(RequestFailure::SessionClosed(_))));
    }

    async fn origin_unsubscribed_by(client: &Session, server: &Session) -> OriginalPublisher {
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(
                &TrackNamespace::from(["ns"]),
                &TrackName::from("track"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        let (namespace, track) = (TrackNamespace::from(["ns"]), TrackName::from("track"));
        let (published, accepted) = within(async {
            tokio::join!(
                origin.publish(client, &namespace, &track),
                accept_publish(server)
            )
        })
        .await;
        published.unwrap();
        unsubscribe_released(&origin, client, server, &accepted).await;
        origin
    }

    async fn unsubscribe_released(
        origin: &OriginalPublisher,
        client: &Session,
        server: &Session,
        accepted: &Subscription,
    ) {
        server.subscriber().unsubscribe(accepted).await.unwrap();
        let unhandled = origin.handle(next_event(client).await).await;
        assert!(unhandled.is_none(), "{unhandled:?}");
    }

    async fn published_group(
        origin: &OriginalPublisher,
        client: &Session,
        server: &Session,
    ) -> Option<(Subscription, Bytes)> {
        let (namespace, track) = (TrackNamespace::from(["ns"]), TrackName::from("track"));
        let (published, accepted) = tokio::join!(
            origin.publish(client, &namespace, &track),
            tokio::time::timeout(NO_EVENT_TIMEOUT, accept_publish(server))
        );
        published.unwrap();
        let accepted = accepted.ok()?;
        origin
            .write_group(
                &TrackNamespace::from(["ns"]),
                &TrackName::from("track"),
                Bytes::from_static(b"again"),
            )
            .await
            .unwrap();
        let payload = next_group_payload(server, &accepted).await;
        Some((accepted, payload))
    }

    #[tokio::test]
    async fn a_track_the_server_unsubscribed_from_is_published_again_once_the_session_reconnects() {
        // Arrange
        let (port, mut sessions, _accept) = spawn_reconnectable_server("republish-reconnect");
        let client = connect_with(port, numbered_tokens(Arc::new(AtomicU64::new(0)))).await;
        let (_, first) = next_session(&mut sessions).await;
        let origin = origin_unsubscribed_by(&client, &first).await;

        // Act
        let on_first = published_group(&origin, &client, &first).await;
        first.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
        let (_, second) = next_session(&mut sessions).await;
        let moved = tokio::time::timeout(RECONNECT_LIMIT, client.moved_past(0)).await;
        let on_second = published_group(&origin, &client, &second).await;

        // Assert: the UNSUBSCRIBE stops PUBLISH only on the connection it came on
        assert!(on_first.is_none(), "{on_first:?}");
        assert_eq!(moved, Ok(true));
        let (_, payload) = on_second.expect("PUBLISH on the new connection");
        assert_eq!(payload, Bytes::from_static(b"again"));
    }

    #[tokio::test]
    async fn a_track_the_old_server_unsubscribed_from_is_published_on_the_new_server_until_it_unsubscribes()
     {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("republish-go-away", Hop::within(version)).await;
            let origin = origin_unsubscribed_by(&client, &server_a).await;

            // Act
            let server_b = server_b.named_by(&server_a).await;
            let moved = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.moved_past(0)).await;
            let on_b = published_group(&origin, &client, &server_b).await;
            if let Some((accepted, _)) = &on_b {
                unsubscribe_released(&origin, &client, &server_b, accepted).await;
            }
            let after_b_unsubscribed = published_group(&origin, &client, &server_b).await;

            // Assert
            assert_eq!(moved, Ok(true));
            let (_, payload) = on_b.expect("PUBLISH on the new server");
            assert_eq!(payload, Bytes::from_static(b"again"));
            assert!(after_b_unsubscribed.is_none(), "{after_b_unsubscribed:?}");
        }
    }

    #[tokio::test]
    async fn a_track_served_during_migration_delivers_objects_before_and_after_the_move() {
        for version in DRAFTS {
            // Arrange: the client carries a subscription, so the migration
            // waits for the new server's answer, while the new server
            // subscribes to a track the client serves.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-served-objects", Hop::within(version)).await;
            let (_carried, _sender_a, _served_a) = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::Subscribe(carried_resubscribe) = next_event(&server_b).await else {
                panic!("expected the carried SUBSCRIBE on the new server");
            };

            let client_app = async {
                let SessionEvent::Subscribe(handler) = next_event(&client).await else {
                    panic!("expected SUBSCRIBE from the new server during migration");
                };
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                let served = handler.into_subscription(track_alias);
                let sender = client.publisher().create_stream(&served);
                let mut before_group = open_subgroup(&sender, 1).await;
                send_payload(&mut before_group, b"before").await;
                assert_eq!(
                    client.connection_generation(),
                    0,
                    "the first object is sent before the move commits"
                );
                within(client.moved_past(0)).await;
                let mut after_group = open_subgroup(&sender, 2).await;
                send_payload(&mut after_group, b"after").await;
                (handler, served, sender, before_group, after_group)
            };
            let server_side = async {
                let mut subscriber = server_b.subscriber();
                let served_b = subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "served".into(),
                        SubscribeOption::default(),
                    )
                    .await
                    .unwrap();
                let mut reader = subscribed_track_reader(&server_b, &served_b).await;
                let before = next_payload(&mut reader).await;
                assert_eq!(
                    client.connection_generation(),
                    0,
                    "the object arrived before the carried subscription was answered"
                );
                let track_alias = carried_resubscribe
                    .ok(0, ContentExists::False)
                    .await
                    .unwrap();
                let _carried = carried_resubscribe.into_subscription(track_alias);
                let after = next_payload(&mut reader).await;
                (before, after)
            };
            // Act
            let ((_handler, _served, _sender, _before_group, _after_group), (before, after)) =
                within(async { tokio::join!(client_app, server_side) }).await;

            // Assert
            assert_eq!(before, payload(1, b"before"), "{version:?}");
            assert_eq!(after, payload(2, b"after"), "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_fetch_on_the_migrating_connection_serves_objects_before_the_move() {
        for version in DRAFTS {
            // Arrange
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-fetch-migrating", Hop::within(version)).await;
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::Subscribe(carried_resubscribe) = next_event(&server_b).await else {
                panic!("expected the carried SUBSCRIBE on the new server");
            };
            let end = location(1, 3);

            let client_app = async {
                let SessionEvent::Fetch(handler) = next_event(&client).await else {
                    panic!("expected FETCH from the new server during migration");
                };
                within(handler.ok(false, end)).await.unwrap();
                let sender = within(client.publisher().create_fetch_stream(handler.request_id))
                    .await
                    .unwrap();
                within(sender.send_object(&fetched_object(0)))
                    .await
                    .unwrap();
                within(sender.close()).await.unwrap();
                handler
            };
            let server_side = async {
                let mut subscriber = server_b.subscriber();
                let handle = subscriber
                    .fetch(
                        TrackNamespace::from(["ns"]),
                        "fetched".into(),
                        location(1, 0),
                        end,
                        FetchOption::default(),
                    )
                    .await
                    .unwrap();
                let mut receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
                let fetched = within(receiver.receive()).await.unwrap();
                assert_eq!(client.connection_generation(), 0);
                let track_alias = carried_resubscribe
                    .ok(0, ContentExists::False)
                    .await
                    .unwrap();
                let _carried = carried_resubscribe.into_subscription(track_alias);
                fetched
            };
            // Act
            let (_handler, fetched) = within(async { tokio::join!(client_app, server_side) }).await;

            // Assert
            assert!(
                matches!(&fetched, Fetch::Object(object) if object.location == location(1, 0)),
                "{version:?}: {fetched:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_subscribed_track_does_not_refuse_its_carried_publish() {
        for version in DRAFTS {
            // Arrange: the client publishes two tracks on the old server. The
            // new server subscribes to the other track while the first
            // carried PUBLISH waits for its answer.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-publish-race", Hop::within(version)).await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["ns"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            for track_name in ["first", "second"] {
                let (published, _accepted) = within(async {
                    tokio::join!(
                        publisher.publish(
                            namespace.clone(),
                            track_name.into(),
                            PublishOption::default()
                        ),
                        accept_publish(&server_a)
                    )
                })
                .await;
                published.unwrap();
            }
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };
            within(announced_b.ok()).await.unwrap();
            let SessionEvent::Publish(first_b) = next_event(&server_b).await else {
                panic!("expected a carried PUBLISH");
            };
            let other = if first_b.track_name == "first" {
                "second"
            } else {
                "first"
            };
            let mut subscriber_b = server_b.subscriber();
            let mut subscribed_b = tokio::spawn(async move {
                subscriber_b
                    .subscribe(namespace, other.into(), SubscribeOption::default())
                    .await
            });
            // draft-23 §3.1: the SUBSCRIBE is not refused for the unsent
            // PUBLISH, so the application answers it.
            let _served = if version == Version::Draft23 {
                let handler = loop {
                    if let SessionEvent::Subscribe(handler) = next_event(&client).await {
                        break handler;
                    }
                };
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                Some(handler.into_subscription(track_alias))
            } else {
                None
            };
            let subscribed_b = within(&mut subscribed_b).await.unwrap();
            within(first_b.ok(128, live_filter(version), true))
                .await
                .unwrap();
            first_b.accept_data_receiver().await;

            // Act: before draft-23 the migration must still carry the other
            // track's PUBLISH.
            if version != Version::Draft23 {
                let SessionEvent::Publish(second_b) =
                    within(server_b.receive_event()).await.unwrap()
                else {
                    panic!("expected the second carried PUBLISH");
                };
                within(second_b.ok(128, live_filter(version), true))
                    .await
                    .unwrap();
                second_b.accept_data_receiver().await;
            }
            within(client.moved_past(0)).await;

            // Assert: before draft-23 both PUBLISHes reached the new server and
            // the crossing SUBSCRIBE was refused as a duplicate; on draft-23
            // the SUBSCRIBE takes the track and its PUBLISH is not sent.
            match (version, &subscribed_b) {
                (Version::Draft14, Err(RequestFailure::Rejected { code, reason, .. })) => {
                    assert_eq!(*code, RequestErrorCode::InternalError, "{version:?}");
                    assert_eq!(reason, "duplicate subscription", "{version:?}");
                }
                (Version::Draft18, Err(RequestFailure::Rejected { code, reason, .. })) => {
                    assert_eq!(
                        *code,
                        RequestErrorCode::DuplicateSubscription,
                        "{version:?}"
                    );
                    assert_eq!(reason, "duplicate subscription", "{version:?}");
                }
                (Version::Draft23, Ok(_)) => {
                    let event =
                        tokio::time::timeout(NO_EVENT_TIMEOUT, server_b.receive_event()).await;
                    assert!(event.is_err(), "{event:?}");
                }
                other => panic!("{version:?}: unexpected answer {other:?}"),
            }
        }
    }

    async fn namespace_state_changes(
        client: &Session,
        namespace: &TrackNamespace,
        expected: usize,
    ) -> Vec<bool> {
        let mut states = Vec::new();
        while states.len() < expected {
            match next_event(client).await {
                SessionEvent::PublishNamespace(handler)
                    if handler.track_namespace == *namespace =>
                {
                    within(handler.ok()).await.unwrap();
                    states.push(true);
                }
                SessionEvent::PublishNamespaceDone(handler)
                    if handler.track_namespace == *namespace =>
                {
                    states.push(false);
                }
                _ => {}
            }
        }
        states
    }

    #[tokio::test]
    async fn a_namespaces_withdrawal_and_reannouncement_keep_the_new_servers_order() {
        for version in DRAFTS {
            // Arrange: the client carries a subscription and a namespace
            // subscription; the migration waits for the carried SUBSCRIBE
            // answer while the new server announces, withdraws and announces
            // a namespace again.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-namespace-order", Hop::within(version)).await;
            let prefix = TrackNamespace::from(["room"]);
            let ns_subscriber = client.subscriber();
            let (subscribed_namespace, ()) = within(async {
                tokio::join!(
                    ns_subscriber
                        .subscribe_namespace(prefix.clone(), NamespaceInterest::Namespaces),
                    async {
                        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await
                        else {
                            panic!("expected SUBSCRIBE_NAMESPACE on A");
                        };
                        within(handler.ok()).await.unwrap();
                    }
                )
            })
            .await;
            subscribed_namespace.unwrap();
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::SubscribeNameSpace(namespace_b) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE_NAMESPACE");
            };
            within(namespace_b.ok()).await.unwrap();
            let SessionEvent::Subscribe(carried_resubscribe) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE");
            };
            let namespace = TrackNamespace::from(["room", "now"]);
            let publisher_b = server_b.publisher();
            let pending_before = within(publisher_b.begin_publish_namespace(namespace.clone()))
                .await
                .unwrap();
            within(publisher_b.publish_namespace_done(namespace.clone()))
                .await
                .unwrap();
            let pending_after = within(publisher_b.begin_publish_namespace(namespace.clone()))
                .await
                .unwrap();
            let attempt_connection = client.context().migrating_connection().unwrap();
            within(async {
                while attempt_connection.event_sender.unread() < 3 {
                    tokio::task::yield_now().await;
                }
            })
            .await;

            // Act: the new server's events must wait for the move and keep
            // their order; releasing the carried SUBSCRIBE commits it.
            let collect = namespace_state_changes(&client, &namespace, 3);
            let release = async {
                let track_alias = carried_resubscribe
                    .ok(0, ContentExists::False)
                    .await
                    .unwrap();
                let _carried = carried_resubscribe.into_subscription(track_alias);
                within(client.moved_past(0)).await;
            };
            let (states, ()) = within(async { tokio::join!(collect, release) }).await;
            drop((pending_before, pending_after));

            // Assert
            assert_eq!(states, vec![true, false, true], "{version:?}");
        }
    }

    #[tokio::test]
    async fn an_old_servers_withdrawal_does_not_hide_the_new_servers_announcement() {
        for version in DRAFTS {
            // Arrange: A announces a namespace; during the migration B
            // announces it again while A withdraws it.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-old-withdrawal", Hop::within(version)).await;
            let namespace = TrackNamespace::from(["room"]);
            let publisher_a = server_a.publisher();
            let (announced, ()) = within(async {
                tokio::join!(publisher_a.publish_namespace(namespace.clone()), async {
                    let SessionEvent::PublishNamespace(handler) = next_event(&client).await else {
                        panic!("expected PUBLISH_NAMESPACE from A");
                    };
                    within(handler.ok()).await.unwrap();
                })
            })
            .await;
            announced.unwrap();
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::Subscribe(carried_resubscribe) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE");
            };
            let pending_b = within(
                server_b
                    .publisher()
                    .begin_publish_namespace(namespace.clone()),
            )
            .await
            .unwrap();
            let attempt_connection = client.context().migrating_connection().unwrap();
            within(async {
                while attempt_connection.event_sender.unread() < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;

            // Act: A withdraws while B's announcement is deferred, then the
            // carried SUBSCRIBE is answered and the move commits.
            within(
                server_a
                    .publisher()
                    .publish_namespace_done(namespace.clone()),
            )
            .await
            .unwrap();
            within(async {
                while client.context().event_sender.unread() < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let collect = namespace_state_changes(&client, &namespace, 2);
            let release = async {
                let track_alias = carried_resubscribe
                    .ok(0, ContentExists::False)
                    .await
                    .unwrap();
                let _carried = carried_resubscribe.into_subscription(track_alias);
                within(client.moved_past(0)).await;
            };
            let (states, ()) = within(async { tokio::join!(collect, release) }).await;
            drop(pending_b);

            // Assert: B's announcement is delivered after A's withdrawal
            assert_eq!(states, vec![false, true], "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_attempt_closes_its_connection_and_unsubscribes_what_the_app_accepted() {
        for version in DRAFTS {
            // Arrange: the current connection is lost and the reconnect
            // attempt hangs on its carried SUBSCRIBE while the application
            // accepts a request on the new connection.
            let (port, mut sessions, _accept) =
                spawn_reconnectable_server_for("session-migration-cancel-cleanup", version);
            let client =
                connect_with_version(port, numbered_tokens(Arc::new(AtomicU64::new(0))), version)
                    .await;
            let (_, server_a) = next_session(&mut sessions).await;
            let _carried = subscribe(&client, &server_a).await;

            let app = async {
                let handler = loop {
                    if let SessionEvent::Subscribe(handler) = next_event(&client).await {
                        break handler;
                    }
                };
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                let served = handler.into_subscription(track_alias);
                let sender = client.publisher().create_stream(&served);
                (handler, served, sender)
            };
            let server_side = async {
                server_a.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
                let (_, server_b) = next_session(&mut sessions).await;
                let SessionEvent::Subscribe(resubscribe) = next_event(&server_b).await else {
                    panic!("expected carried SUBSCRIBE");
                };
                let mut subscriber = server_b.subscriber();
                let _served_b = subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "served".into(),
                        SubscribeOption::default(),
                    )
                    .await
                    .unwrap();
                (server_b, resubscribe)
            };
            let ((handler, served, _sender), (server_b, resubscribe)) =
                within(async { tokio::join!(app, server_side) }).await;

            // Act: let the reconnect deadline cancel the attempt.
            let events = within(async {
                let mut events = Vec::new();
                loop {
                    match client.receive_event().await {
                        Ok(SessionEvent::Disconnected()) => break events,
                        Ok(event) => events.push(event),
                        Err(_) => break events,
                    }
                }
            })
            .await;

            // Assert: the attempt's connection is closed and the accepted
            // SUBSCRIBE ends once with an Unsubscribe event.
            let closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_b.closed()).await;
            assert!(
                closed.is_ok(),
                "{version:?}: the attempt connection stayed open"
            );
            let unsubscribed: Vec<u64> = events
                .iter()
                .filter_map(|event| match event {
                    SessionEvent::Unsubscribe(handler) => Some(handler.subscribe_id()),
                    _ => None,
                })
                .collect();
            assert_eq!(unsubscribed, vec![served.request_id()], "{version:?}");
            drop((handler, resubscribe));
        }
    }

    #[tokio::test]
    async fn deferred_events_count_against_the_unread_budget() {
        use crate::modules::moqt::domains::session_events::MAX_UNREAD_EVENTS;
        use futures::FutureExt;

        // Arrange: fill a connection's queue and move every event into the
        // migration's deferred queue.
        let (sender, receiver) = session_events::channel();
        let mut events = Events::new(receiver);
        for _ in 0..MAX_UNREAD_EVENTS {
            sender.send(SessionEvent::ProtocolViolation()).unwrap();
        }
        for _ in 0..MAX_UNREAD_EVENTS {
            let event = events.receiver.recv().await.unwrap();
            events.defer(event);
        }
        tokio::task::yield_now().await;
        let deferred_full = sender.has_room().now_or_never();
        let deferred_unread = sender.unread();

        // Act: handing a deferred event on frees its room.
        let handed_on = events.recv().await;
        tokio::task::yield_now().await;
        let room = sender.has_room().now_or_never();

        // Assert: deferred events still hold the unread budget
        assert!(handed_on.is_some());
        assert_eq!(deferred_unread, MAX_UNREAD_EVENTS);
        assert_eq!((deferred_full, room), (None, Some(())));
    }

    #[tokio::test]
    async fn a_migration_commits_at_and_past_the_unread_budget_of_deferred_events() {
        use crate::modules::moqt::domains::session_events::MAX_UNREAD_EVENTS;

        for version in DRAFTS {
            for deferred_count in [MAX_UNREAD_EVENTS, MAX_UNREAD_EVENTS + 1] {
                // Arrange
                let Migration {
                    client,
                    server_a,
                    server_b,
                } = Migration::connect(
                    &format!("session-migration-deferred-budget-{deferred_count}"),
                    Hop::within(version),
                )
                .await;
                let prefix = TrackNamespace::from(["gone"]);
                let ns_subscriber = client.subscriber();
                let (subscribed_namespace, ()) = within(async {
                    tokio::join!(
                        ns_subscriber
                            .subscribe_namespace(prefix.clone(), NamespaceInterest::Namespaces),
                        async {
                            let SessionEvent::SubscribeNameSpace(handler) =
                                next_event(&server_a).await
                            else {
                                panic!("expected SUBSCRIBE_NAMESPACE on A");
                            };
                            within(handler.ok()).await.unwrap();
                        }
                    )
                })
                .await;
                subscribed_namespace.unwrap();
                let _carried = subscribe(&client, &server_a).await;
                let port = server_b.port;
                within(async {
                    server_a
                        .go_away(format!("moqt://127.0.0.1:{port}"))
                        .await
                        .unwrap();
                })
                .await;
                let server_b = server_b.accept.await.unwrap();
                let SessionEvent::SubscribeNameSpace(namespace_b) = next_event(&server_b).await
                else {
                    panic!("expected carried SUBSCRIBE_NAMESPACE");
                };
                within(namespace_b.ok()).await.unwrap();
                let SessionEvent::Subscribe(carried_resubscribe) = next_event(&server_b).await
                else {
                    panic!("expected carried SUBSCRIBE");
                };
                let publisher_b = server_b.publisher();
                let mut pending = Vec::new();
                for index in 0..deferred_count {
                    let namespace = TrackNamespace::from(["gone".to_string(), index.to_string()]);
                    pending.push(
                        within(publisher_b.begin_publish_namespace(namespace))
                            .await
                            .unwrap(),
                    );
                }
                let attempt_connection = client.context().migrating_connection().unwrap();
                within(async {
                    while attempt_connection.event_sender.unread() < deferred_count {
                        tokio::task::yield_now().await;
                    }
                })
                .await;

                // Act: the carried SUBSCRIBE response still commits the move,
                // although the deferred events hold the whole unread budget
                // or exceed it.
                let track_alias = carried_resubscribe
                    .ok(0, ContentExists::False)
                    .await
                    .unwrap();
                let _carried = carried_resubscribe.into_subscription(track_alias);
                within(client.moved_past(0)).await;
                let mut delivered = 0;
                while delivered < deferred_count {
                    match next_event(&client).await {
                        SessionEvent::PublishNamespace(handler)
                            if handler.track_namespace.starts_with(&prefix) =>
                        {
                            within(handler.ok()).await.unwrap();
                            delivered += 1;
                        }
                        _ => {}
                    }
                }
                drop(pending);

                // Assert
                assert_eq!(delivered, deferred_count, "{version:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_track_request_during_the_namespace_phase_is_answered_in_time() {
        for version in DRAFTS {
            // Arrange: the client carries a subscription while server B sends
            // its own SUBSCRIBE before answering PUBLISH_NAMESPACE and waits
            // for that SUBSCRIBE's answer before answering the carried one.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-request-in-namespace-phase",
                Hop::within(version),
            )
            .await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["pub"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();

            // Act: B waits for its SUBSCRIBE answer while its namespace
            // answer is still pending.
            let app = async {
                let SessionEvent::Subscribe(handler) = next_event(&client).await else {
                    panic!("expected SUBSCRIBE from the new server");
                };
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                let _served = handler.into_subscription(track_alias);
            };
            let server = async {
                let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await
                else {
                    panic!("expected carried PUBLISH_NAMESPACE");
                };
                let mut subscriber_b = server_b.subscriber();
                let subscribed_b = subscriber_b
                    .subscribe(
                        namespace.clone(),
                        "asked".into(),
                        SubscribeOption::default(),
                    )
                    .await;
                within(announced_b.ok()).await.unwrap();
                let SessionEvent::Subscribe(carried) = next_event(&server_b).await else {
                    panic!("expected carried SUBSCRIBE");
                };
                let track_alias = within(carried.ok(0, ContentExists::False)).await.unwrap();
                let _carried = carried.into_subscription(track_alias);
                subscribed_b
            };
            let (_, subscribed_b) =
                tokio::time::timeout(MIGRATION_TIMEOUT, async { tokio::join!(app, server) })
                    .await
                    .expect(
                        "the SUBSCRIBE arrived during the namespace phase and was answered in time",
                    );

            // Assert
            assert!(subscribed_b.is_ok(), "{version:?}: {subscribed_b:?}");
            assert!(within(client.moved_past(0)).await, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_track_request_during_the_carried_publish_phase_is_answered_in_time() {
        for version in DRAFTS {
            // Arrange: server B sends its own SUBSCRIBE while the carried
            // PUBLISH waits for its answer, and answers that PUBLISH only
            // once the SUBSCRIBE is answered.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-request-in-publish-phase",
                Hop::within(version),
            )
            .await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["pub"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            let (published, _accepted) = within(async {
                tokio::join!(
                    publisher.publish(namespace.clone(), "pushed".into(), PublishOption::default()),
                    accept_publish(&server_a)
                )
            })
            .await;
            let _published = published.unwrap();
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();

            // Act: B sends SUBSCRIBE while the carried PUBLISH awaits its answer.
            let app = async {
                let SessionEvent::Subscribe(handler) = next_event(&client).await else {
                    panic!("expected SUBSCRIBE from the new server");
                };
                let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                let _served = handler.into_subscription(track_alias);
            };
            let server = async {
                let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await
                else {
                    panic!("expected carried PUBLISH_NAMESPACE");
                };
                within(announced_b.ok()).await.unwrap();
                let SessionEvent::Publish(publish_b) = next_event(&server_b).await else {
                    panic!("expected carried PUBLISH");
                };
                let mut subscriber_b = server_b.subscriber();
                let subscribed_b = subscriber_b
                    .subscribe(
                        namespace.clone(),
                        "asked".into(),
                        SubscribeOption::default(),
                    )
                    .await;
                within(publish_b.ok(128, live_filter(version), true))
                    .await
                    .unwrap();
                publish_b.accept_data_receiver().await;
                let SessionEvent::Subscribe(carried) = next_event(&server_b).await else {
                    panic!("expected carried SUBSCRIBE");
                };
                let track_alias = within(carried.ok(0, ContentExists::False)).await.unwrap();
                let _carried = carried.into_subscription(track_alias);
                subscribed_b
            };
            let (_, subscribed_b) =
                tokio::time::timeout(MIGRATION_TIMEOUT, async { tokio::join!(app, server) })
                    .await
                    .expect(
                        "the SUBSCRIBE arrived during the PUBLISH phase and was answered in time",
                    );

            // Assert
            assert!(subscribed_b.is_ok(), "{version:?}: {subscribed_b:?}");
            assert!(within(client.moved_past(0)).await, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_publish_answered_while_the_attempt_waits_for_the_carried_lock_is_carried() {
        for version in DRAFTS {
            // Arrange: the application publishes while the client connects
            // to the new server, and the old server answers the PUBLISH only
            // after the migration is waiting for the carried lock.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-publish-in-flight", Hop::within(version))
                .await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["ns"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            let publishing = tokio::spawn({
                let publisher = client.publisher();
                let namespace = namespace.clone();
                async move {
                    publisher
                        .publish(namespace, "late".into(), PublishOption::default())
                        .await
                }
            });
            let SessionEvent::Publish(held) = next_event(&server_a).await else {
                panic!("expected PUBLISH on the old server");
            };
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let carried = client.context().carried.as_ref().unwrap();
            within(async {
                while carried.try_read().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await;

            // Act: answer the PUBLISH while the attempt waits for the lock.
            within(held.ok(128, live_filter(version), true))
                .await
                .unwrap();
            held.accept_data_receiver().await;
            let _published = within(publishing).await.unwrap().unwrap();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };
            within(announced_b.ok()).await.unwrap();
            let carried_publish = within(server_b.receive_event()).await;

            // Assert: the accepted PUBLISH is replayed on the new server.
            assert!(
                matches!(carried_publish, Ok(SessionEvent::Publish(_))),
                "{version:?}: {carried_publish:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_track_ended_before_its_carried_publish_replay_is_not_republished() {
        for version in DRAFTS {
            // Arrange: the client publishes a track and starts a migration.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-publish-ended", Hop::within(version)).await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["ns"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            let (published, _accepted) = within(async {
                tokio::join!(
                    publisher.publish(
                        TrackNamespace::from(["ns"]),
                        "old".into(),
                        PublishOption::default()
                    ),
                    accept_publish(&server_a)
                )
            })
            .await;
            let published = published.unwrap();
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };

            // Act: end the publication before the new server accepts the
            // namespace the migration is waiting on.
            within(publisher.publish_done(
                &published,
                PublishDoneCode::TrackEnded,
                0,
                String::new(),
            ))
            .await
            .unwrap();
            within(announced_b.ok()).await.unwrap();
            let stale = tokio::select! {
                event = server_b.receive_event() => Some(event),
                moved = within(client.moved_past(0)) => {
                    assert!(moved, "{version:?}");
                    None
                }
            };

            // Assert: the ended track is not replayed on the new server.
            assert!(stale.is_none(), "{version:?}: {stale:?}");
        }
    }

    #[tokio::test]
    async fn a_track_ended_while_its_carried_publish_replays_gets_publish_done() {
        for version in DRAFTS {
            // Arrange: the carried PUBLISH is replaying and awaits B's answer.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-publish-ended-while-replaying",
                Hop::within(version),
            )
            .await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["ns"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            let (published, _accepted) = within(async {
                tokio::join!(
                    publisher.publish(namespace.clone(), "track".into(), PublishOption::default()),
                    accept_publish(&server_a)
                )
            })
            .await;
            let published = published.unwrap();
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };
            within(announced_b.ok()).await.unwrap();
            let SessionEvent::Publish(publish_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH");
            };
            let (seen_sender, seen_receiver) = tokio::sync::oneshot::channel();
            let (resume_sender, resume_receiver) = tokio::sync::oneshot::channel();

            // Act: end the publication while B holds PUBLISH_OK, then let B answer.
            let server_side = async move {
                seen_sender.send(()).unwrap();
                resume_receiver.await.unwrap();
                within(publish_b.ok(128, live_filter(version), true))
                    .await
                    .unwrap();
                publish_b.accept_data_receiver().await;
                let event = tokio::time::timeout(Duration::from_secs(2), server_b.receive_event())
                    .await
                    .expect("expected PUBLISH_DONE on the new server")
                    .unwrap();
                let SessionEvent::PublishDone(done) = &event else {
                    panic!("{version:?}: {event:?}");
                };
                assert_eq!(
                    done.status_code(),
                    PublishDoneCode::TrackEnded,
                    "{version:?}"
                );
                assert_eq!(done.stream_count(), 0, "{version:?}");
            };
            let client_side = async {
                seen_receiver.await.unwrap();
                within(publisher.publish_done(
                    &published,
                    PublishDoneCode::TrackEnded,
                    3,
                    String::new(),
                ))
                .await
                .unwrap();
                resume_sender.send(()).unwrap();
                assert!(within(client.moved_past(0)).await, "{version:?}");
            };
            within(async { tokio::join!(client_side, server_side) }).await;

            // Assert: the ended publication has no target on the new connection.
            assert!(
                client
                    .context()
                    .publish_subscription_targets(LogicalId::new(published.request_id()))
                    .is_empty(),
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_carried_publish_releases_its_reservation_for_a_crossing_subscribe() {
        for version in DRAFTS {
            // Arrange: the client carries two published tracks; B refuses the
            // first and holds the second PUBLISH unanswered.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect(
                "session-migration-refused-reservation",
                Hop::within(version),
            )
            .await;
            let publisher = client.publisher();
            let namespace = TrackNamespace::from(["ns"]);
            let (announced, ()) = within(async {
                tokio::join!(
                    publisher.publish_namespace(namespace.clone()),
                    accept_namespace(&server_a)
                )
            })
            .await;
            announced.unwrap();
            for track_name in ["first", "second"] {
                let (published, _accepted) = within(async {
                    tokio::join!(
                        publisher.publish(
                            namespace.clone(),
                            track_name.into(),
                            PublishOption::default()
                        ),
                        accept_publish(&server_a)
                    )
                })
                .await;
                published.unwrap();
            }
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::PublishNamespace(announced_b) = next_event(&server_b).await else {
                panic!("expected carried PUBLISH_NAMESPACE");
            };
            within(announced_b.ok()).await.unwrap();
            let SessionEvent::Publish(first_b) = next_event(&server_b).await else {
                panic!("expected a carried PUBLISH");
            };
            let refused_track = first_b.track_name.clone();
            within(first_b.error(RequestErrorCode::Uninterested, "later".into()))
                .await
                .unwrap();
            let SessionEvent::Publish(second_b) = next_event(&server_b).await else {
                panic!("expected the second carried PUBLISH");
            };

            // Act: B subscribes to the refused track while the second
            // carried PUBLISH is still waiting for its answer.
            let app = async {
                loop {
                    if let SessionEvent::Subscribe(handler) = next_event(&client).await {
                        let track_alias = handler.ok(0, ContentExists::False).await.unwrap();
                        return handler.into_subscription(track_alias);
                    }
                }
            };
            let server = async {
                let mut subscriber_b = server_b.subscriber();
                let subscribed_b = subscriber_b
                    .subscribe(namespace.clone(), refused_track, SubscribeOption::default())
                    .await;
                within(second_b.ok(128, live_filter(version), true))
                    .await
                    .unwrap();
                second_b.accept_data_receiver().await;
                subscribed_b
            };
            let (_served, subscribed_b) = within(async { tokio::join!(app, server) }).await;

            // Assert: the subscription was accepted, not refused as duplicate.
            assert!(subscribed_b.is_ok(), "{version:?}: {subscribed_b:?}");
            assert!(within(client.moved_past(0)).await, "{version:?}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_attempt_ends_accepted_publish_and_fetch_once() {
        for version in DRAFTS {
            // Arrange: the current connection is lost and the reconnect
            // attempt hangs on its carried SUBSCRIBE while B sends requests
            // the application accepts on the new connection.
            let (port, mut sessions, _accept) =
                spawn_reconnectable_server_for("session-migration-cancel-publish-fetch", version);
            let client =
                connect_with_version(port, numbered_tokens(Arc::new(AtomicU64::new(0))), version)
                    .await;
            let (_, server_a) = next_session(&mut sessions).await;
            let _carried = subscribe(&client, &server_a).await;
            server_a.close_with_error(TerminationErrorCode::ExpiredAuthToken, "expired");
            let (_, server_b) = next_session(&mut sessions).await;
            let SessionEvent::Subscribe(_resubscribe) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE");
            };
            let publisher_b = server_b.publisher();
            let (sent, accepted) = within(async {
                tokio::join!(
                    publisher_b.publish(
                        TrackNamespace::from(["ns"]),
                        "push".into(),
                        PublishOption::default()
                    ),
                    accept_publish(&client)
                )
            })
            .await;
            let sent = sent.unwrap();
            let end = location(1, 3);
            let mut subscriber_b = server_b.subscriber();
            let (fetched, (fetch_handler, fetch_stream)) = within(async {
                tokio::join!(
                    subscriber_b.fetch(
                        TrackNamespace::from(["ns"]),
                        "fetch".into(),
                        location(1, 0),
                        end,
                        FetchOption::default()
                    ),
                    async {
                        let SessionEvent::Fetch(handler) = next_event(&client).await else {
                            panic!("expected FETCH from the new server");
                        };
                        within(handler.ok(false, end)).await.unwrap();
                        let sender =
                            within(client.publisher().create_fetch_stream(handler.request_id))
                                .await
                                .unwrap();
                        (handler, sender)
                    }
                )
            })
            .await;
            let fetch = fetched.unwrap();
            let _fetch_stream = fetch_stream;
            let (served, (_, _, subscribed)) = within(async {
                tokio::join!(
                    subscriber_b.subscribe(
                        TrackNamespace::from(["ns"]),
                        "serve".into(),
                        SubscribeOption::default()
                    ),
                    serve_subscribe(&client)
                )
            })
            .await;
            let _served = served.unwrap();
            let attempt_connection = client.context().migrating_connection().unwrap();

            // Act: B ends its PUBLISH and cancels its FETCH, then the
            // reconnect deadline cancels the attempt.
            within(publisher_b.publish_done(&sent, PublishDoneCode::TrackEnded, 0, String::new()))
                .await
                .unwrap();
            within(subscriber_b.fetch_cancel(&fetch)).await.unwrap();
            within(async {
                while attempt_connection.event_sender.unread() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let events = within(async {
                let mut events = Vec::new();
                loop {
                    match client.receive_event().await {
                        Ok(SessionEvent::Disconnected()) => break events,
                        Ok(event) => events.push(event),
                        Err(_) => break events,
                    }
                }
            })
            .await;
            let closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_b.closed()).await;

            // Assert: each accepted request on the attempt ends once with its
            // own terminal event.
            assert!(
                closed.is_ok(),
                "{version:?}: the attempt connection stayed open"
            );
            let mut unsubscribed = Vec::new();
            let mut publish_done = Vec::new();
            let mut fetch_cancel = Vec::new();
            for event in &events {
                match event {
                    SessionEvent::Unsubscribe(handler) => unsubscribed.push(handler.subscribe_id()),
                    SessionEvent::PublishDone(handler) => publish_done.push(handler.request_id()),
                    SessionEvent::FetchCancel(handler) => fetch_cancel.push(handler.request_id()),
                    _ => {}
                }
            }
            assert_eq!(unsubscribed, vec![subscribed.request_id()], "{version:?}");
            assert_eq!(publish_done, vec![accepted.request_id()], "{version:?}");
            assert_eq!(fetch_cancel, vec![fetch_handler.request_id], "{version:?}");
            drop((fetch_handler, _served, _carried));
        }
    }

    #[tokio::test]
    async fn a_finished_fetch_lets_the_old_server_close_without_events() {
        for version in DRAFTS {
            // Arrange: the client serves a FETCH from A to its end, then A sends GOAWAY.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-finished-fetch", Hop::within(version)).await;
            let end = location(1, 2);
            let mut fetcher = server_a.subscriber();
            let (fetched, ()) = within(async {
                tokio::join!(
                    fetcher.fetch(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        location(1, 0),
                        end,
                        FetchOption::default(),
                    ),
                    async {
                        let SessionEvent::Fetch(handler) = next_event(&client).await else {
                            panic!("expected FETCH");
                        };
                        within(handler.ok(false, end)).await.unwrap();
                        let sender =
                            within(client.publisher().create_fetch_stream(handler.request_id))
                                .await
                                .unwrap();
                        for object_id in [0, 1] {
                            within(sender.send_object(&fetched_object(object_id)))
                                .await
                                .unwrap();
                        }
                        within(sender.close()).await.unwrap();
                    }
                )
            })
            .await;
            let fetch = fetched.unwrap();
            let mut receiver = within(fetcher.accept_fetch_receiver(&fetch)).await.unwrap();
            for _ in 0..2 {
                let object = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
                assert!(
                    matches!(object, Ok(Ok(Fetch::Object(_)))),
                    "{version:?}: {object:?}"
                );
            }
            let fin = tokio::time::timeout(HANDSHAKE_TIMEOUT, receiver.receive()).await;
            assert!(matches!(fin, Ok(Ok(Fetch::End))), "{version:?}: {fin:?}");

            // Act: migrate to B and wait for the client to close A.
            let _server_b = server_b.named_by(&server_a).await;
            assert!(within(client.moved_past(0)).await, "{version:?}");
            let close = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_a.closed()).await;
            let spurious = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;

            // Assert: the finished FETCH no longer holds A, and no FetchCancel follows.
            assert!(close.is_ok(), "{version:?}: A stayed open");
            assert!(spurious.is_err(), "{version:?}: {spurious:?}");
        }
    }

    #[tokio::test]
    async fn an_unsubscribed_publish_lets_the_old_server_close_without_events() {
        for version in DRAFTS {
            // Arrange: A publishes to the client, the client unsubscribes, then A sends GOAWAY.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-unsubscribed-publish", Hop::within(version)).await;
            let publisher_a = server_a.publisher();
            let (sent, accepted) = within(async {
                tokio::join!(
                    publisher_a.publish(
                        TrackNamespace::from(["ns"]),
                        "push".into(),
                        PublishOption::default()
                    ),
                    accept_publish(&client)
                )
            })
            .await;
            let _sent = sent.unwrap();
            within(client.subscriber().unsubscribe(&accepted))
                .await
                .unwrap();
            let SessionEvent::Unsubscribe(_) = next_event(&server_a).await else {
                panic!("expected UNSUBSCRIBE on A");
            };

            // Act: migrate to B and wait for the client to close A.
            let _server_b = server_b.named_by(&server_a).await;
            assert!(within(client.moved_past(0)).await, "{version:?}");
            let close = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_a.closed()).await;
            let spurious = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;

            // Assert: the unsubscribed PUBLISH no longer holds A, and no PublishDone follows.
            assert!(close.is_ok(), "{version:?}: A stayed open");
            assert!(spurious.is_err(), "{version:?}: {spurious:?}");
        }
    }

    #[tokio::test]
    async fn an_active_incoming_publish_does_not_hold_the_old_server_open() {
        for version in DRAFTS {
            // Arrange: A publishes to the client and stays subscribed when A sends GOAWAY.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("migration-active-publish", Hop::within(version)).await;
            let publisher_a = server_a.publisher();
            let (sent, accepted) = within(async {
                tokio::join!(
                    publisher_a.publish(
                        TrackNamespace::from(["ns"]),
                        "push".into(),
                        PublishOption::default()
                    ),
                    accept_publish(&client)
                )
            })
            .await;
            let _sent = sent.unwrap();
            let request_id = accepted.request_id();

            // Act: migrate to B and wait for the client to close A.
            let _server_b = server_b.named_by(&server_a).await;
            assert!(within(client.moved_past(0)).await, "{version:?}");
            let close = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_a.closed()).await;

            // Assert: A closes, and its accepted PUBLISH ends once with GoingAway.
            assert!(close.is_ok(), "{version:?}: A stayed open");
            let event = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;
            let Ok(Ok(SessionEvent::PublishDone(done))) = event else {
                panic!("{version:?}: {event:?}");
            };
            assert_eq!(done.request_id(), request_id, "{version:?}");
            assert_eq!(
                done.status_code(),
                PublishDoneCode::GoingAway,
                "{version:?}"
            );
            let after = tokio::time::timeout(NO_EVENT_TIMEOUT, client.receive_event()).await;
            assert!(after.is_err(), "{version:?}: {after:?}");
        }
    }

    #[tokio::test]
    async fn deferred_events_past_the_cap_fail_the_migration_attempt() {
        let cap = MAX_DEFERRED_EVENTS;

        for version in DRAFTS {
            // Arrange: a carried subscription keeps the move pending on B while
            // B holds back namespace events on the attempt's deferred queue.
            let Migration {
                client,
                server_a,
                server_b,
            } = Migration::connect("session-migration-deferred-cap", Hop::within(version)).await;
            let prefix = TrackNamespace::from(["gone"]);
            let ns_subscriber = client.subscriber();
            let (subscribed_namespace, ()) = within(async {
                tokio::join!(
                    ns_subscriber
                        .subscribe_namespace(prefix.clone(), NamespaceInterest::Namespaces),
                    async {
                        let SessionEvent::SubscribeNameSpace(handler) = next_event(&server_a).await
                        else {
                            panic!("expected SUBSCRIBE_NAMESPACE on A");
                        };
                        within(handler.ok()).await.unwrap();
                    }
                )
            })
            .await;
            subscribed_namespace.unwrap();
            let _carried = subscribe(&client, &server_a).await;
            let port = server_b.port;
            within(async {
                server_a
                    .go_away(format!("moqt://127.0.0.1:{port}"))
                    .await
                    .unwrap();
            })
            .await;
            let server_b = server_b.accept.await.unwrap();
            let SessionEvent::SubscribeNameSpace(namespace_b) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE_NAMESPACE");
            };
            within(namespace_b.ok()).await.unwrap();
            let SessionEvent::Subscribe(_resubscribe) = next_event(&server_b).await else {
                panic!("expected carried SUBSCRIBE");
            };
            let publisher_b = server_b.publisher();
            let mut pending = Vec::new();

            // Act: B sends one more deferred event than the cap allows.
            for index in 0..=cap {
                let namespace = TrackNamespace::from(["gone".to_string(), index.to_string()]);
                match within(publisher_b.begin_publish_namespace(namespace)).await {
                    Ok(announced) => pending.push(announced),
                    Err(_) => break,
                }
            }
            let closed = tokio::time::timeout(HANDSHAKE_TIMEOUT, server_b.closed()).await;

            // Assert: the attempt failed and closed B; the session stays on A.
            assert!(
                closed.is_ok(),
                "{version:?}: the attempt connection stayed open"
            );
            assert_eq!(client.connection_generation(), 0, "{version:?}");
            drop(pending);
        }
    }

    /// Announces "ns", so a move sends PUBLISH_NAMESPACE before the PUBLISHes.
    async fn client_announces(client: &Session, server: &Session) {
        let publisher = client.publisher();
        let (announced, ()) = within(async {
            tokio::join!(
                publisher.publish_namespace(TrackNamespace::from(["ns"])),
                accept_namespace(server)
            )
        })
        .await;
        announced.unwrap();
    }

    /// A client whose PUBLISH "late" server A has not answered when its GOAWAY
    /// makes the client dial server B, which answers no SETUP yet.
    struct PublishInFlight {
        client: Session,
        server_a: Session,
        held: PublishHandler,
        publishing: tokio::task::JoinHandle<Result<Subscription, RequestFailure>>,
        dialing_b: Handshake,
    }

    async fn publish_in_flight_at_go_away(name: &str, version: Version) -> PublishInFlight {
        let (port_a, accept_a) = spawn_server(&format!("{name}-a"), version);
        let (port_b, handshake_b) =
            spawn_native_server_handshake_offering(&format!("{name}-b"), &[version]);
        let client = connect(port_a, version).await;
        let server_a = accept_a.await.unwrap();
        client_announces(&client, &server_a).await;
        let publisher = client.publisher();
        let publishing = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    "late".into(),
                    PublishOption::default(),
                )
                .await
        });
        let SessionEvent::Publish(held) = next_event(&server_a).await else {
            panic!("expected PUBLISH on the old server");
        };
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let dialing_b = within(handshake_b).await.unwrap();
        PublishInFlight {
            client,
            server_a,
            held,
            publishing,
            dialing_b,
        }
    }

    async fn accept_dial(dialing: Handshake) -> Session {
        within(dialing.accept(&Span::current())).await.unwrap()
    }

    /// Accepts the PUBLISH and unsubscribes from it at once, as a draining
    /// server nobody takes the track from does.
    async fn accept_and_unsubscribe(server: &Session, publish: &PublishHandler) {
        let accepted = within(publish.ok(128, live_filter(server.version()), true))
            .await
            .unwrap();
        within(server.subscriber().unsubscribe(&accepted))
            .await
            .unwrap();
    }

    /// Returns once the client has read what `server` sent before this call,
    /// failing on any event the application got for it.
    async fn client_reads_from(client: &Session, server: &Session) {
        let mut subscriber = server.subscriber();
        let (_, ()) = tokio::join!(
            subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "marker".into(),
                SubscribeOption::default()
            ),
            async {
                let event = next_event(client).await;
                let SessionEvent::Subscribe(marker) = event else {
                    panic!("expected only the marker SUBSCRIBE, got {event:?}");
                };
                marker
                    .error(RequestErrorCode::InternalError, String::new())
                    .await
                    .unwrap();
            }
        );
    }

    async fn expect_unsubscribed(client: &Session, request_id: u64) {
        let event = next_event(client).await;
        let SessionEvent::Unsubscribe(handler) = event else {
            panic!("expected UNSUBSCRIBE, got {event:?}");
        };
        assert_eq!(handler.subscribe_id(), request_id);
    }

    async fn assert_no_event(session: &Session) {
        let event = tokio::time::timeout(NO_EVENT_TIMEOUT, session.receive_event()).await;
        assert!(event.is_err(), "{event:?}");
    }

    #[tokio::test]
    async fn a_publish_in_flight_at_go_away_sends_to_the_new_server_after_the_old_one_unsubscribes()
    {
        // Arrange
        let (port_a, accept_a) = spawn_server("migration-late-origin-a", Version::Draft18);
        let (port_b, accept_b) = spawn_server("migration-late-origin-b", Version::Draft18);
        let client = Arc::new(connect(port_a, Version::Draft18).await);
        let server_a = accept_a.await.unwrap();
        let namespace = TrackNamespace::from(["ns"]);
        let name = TrackName::from("late");
        let origin = Arc::new(OriginalPublisher::default());
        origin
            .ensure_track(
                &namespace,
                &name,
                0,
                Retention::For(Duration::from_secs(60)),
            )
            .await
            .unwrap();
        client_announces(&client, &server_a).await;
        let app = tokio::spawn({
            let (client, origin) = (client.clone(), origin.clone());
            async move {
                while let Ok(event) = client.receive_event().await {
                    origin.handle(event).await;
                }
            }
        });
        let old_server = async {
            let SessionEvent::Publish(held) = next_event(&server_a).await else {
                panic!("expected PUBLISH on the old server");
            };
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            accept_and_unsubscribe(&server_a, &held).await;
        };

        // Act
        let (published, ()) =
            within(async { tokio::join!(origin.publish(&client, &namespace, &name), old_server) })
                .await;
        published.unwrap();
        let server_b = accept_b.await.unwrap();
        accept_namespace(&server_b).await;
        let accepted_b = accept_publish(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        let old_closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;
        let mut reader = subscribed_track_reader(&server_b, &accepted_b).await;
        origin
            .write(
                &namespace,
                &name,
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"on b")),
            )
            .await
            .unwrap();
        let received = next_payload(&mut reader).await;
        app.abort();

        // Assert
        assert_eq!(old_closed.expect("A is released").code, Some(0));
        assert_eq!(received.1, Bytes::from_static(b"on b"));
    }

    #[tokio::test]
    async fn an_unsubscribe_before_the_snapshot_keeps_a_publish_in_flight_at_go_away() {
        // Arrange: the attempt has its new connection and waits to snapshot
        // the PUBLISHes it carries.
        let in_flight =
            publish_in_flight_at_go_away("migration-late-snapshot", Version::Draft18).await;
        let PublishInFlight {
            client,
            server_a,
            held,
            publishing,
            dialing_b,
        } = in_flight;
        let steps = &client.context().update_steps;
        steps.hold_all();
        let server_b = accept_dial(dialing_b).await;
        within(async {
            while steps.held().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        // Act
        accept_and_unsubscribe(&server_a, &held).await;
        let published = within(publishing).await.unwrap().unwrap();
        client_reads_from(&client, &server_a).await;
        steps.pass();
        accept_namespace(&server_b).await;
        let accepted_b = accept_publish(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        let mut writer = TrackWriter::new(client.publisher().create_stream(&published), 0);
        writer
            .write_group(Bytes::from_static(b"on b"))
            .await
            .unwrap();

        // Assert
        assert_eq!(
            next_group_payload(&server_b, &accepted_b).await,
            Bytes::from_static(b"on b")
        );
        assert_no_event(&client).await;
    }

    #[tokio::test]
    async fn an_unsubscribe_while_the_new_server_holds_the_publish_reaches_only_the_old_server() {
        // Arrange
        let PublishInFlight {
            client,
            server_a,
            held,
            publishing,
            dialing_b,
        } = publish_in_flight_at_go_away("migration-late-resent", Version::Draft18).await;
        let accepted_a = within(held.ok(128, live_filter(server_a.version()), true))
            .await
            .unwrap();
        let published = within(publishing).await.unwrap().unwrap();
        let server_b = accept_dial(dialing_b).await;
        accept_namespace(&server_b).await;
        let SessionEvent::Publish(on_b) = next_event(&server_b).await else {
            panic!("expected carried PUBLISH");
        };

        // Act
        within(server_a.subscriber().unsubscribe(&accepted_a))
            .await
            .unwrap();
        client_reads_from(&client, &server_a).await;
        let accepted_b = within(on_b.ok(128, live_filter(server_b.version()), true))
            .await
            .unwrap();
        assert!(within(client.moved_past(0)).await);
        let old_closed = tokio::time::timeout(DISCONNECT_TIMEOUT, server_a.closed()).await;
        assert_no_event(&client).await;
        within(server_b.subscriber().unsubscribe(&accepted_b))
            .await
            .unwrap();

        // Assert: only the new server's UNSUBSCRIBE reaches the application
        assert_eq!(old_closed.expect("A is released").code, Some(0));
        expect_unsubscribed(&client, published.request_id()).await;
        assert_no_event(&client).await;
    }

    #[tokio::test]
    async fn a_publish_unsubscribed_by_the_old_server_and_refused_by_the_new_one_ends_once() {
        // Arrange
        let PublishInFlight {
            client,
            server_a,
            held,
            publishing,
            dialing_b,
        } = publish_in_flight_at_go_away("migration-late-refused", Version::Draft18).await;
        accept_and_unsubscribe(&server_a, &held).await;
        let published = within(publishing).await.unwrap().unwrap();
        client_reads_from(&client, &server_a).await;
        let server_b = accept_dial(dialing_b).await;
        accept_namespace(&server_b).await;
        let SessionEvent::Publish(on_b) = next_event(&server_b).await else {
            panic!("expected carried PUBLISH");
        };

        // Act
        within(on_b.error(RequestErrorCode::InternalError, String::new()))
            .await
            .unwrap();

        // Assert: told once, also after the old connection is gone
        expect_unsubscribed(&client, published.request_id()).await;
        within(server_a.closed()).await;
        assert_no_event(&client).await;
        assert!(
            !client
                .context()
                .has_publish_subscription(LogicalId::new(published.request_id()))
        );
    }

    #[tokio::test]
    async fn a_publish_unsubscribed_by_the_old_server_ends_once_when_the_migration_fails() {
        // Arrange: both attempts are refused for their token, so the session
        // stays on the old server.
        const URL: &str = "moqt://localhost";
        let endpoint = Arc::new(ScriptedEndpoint::default());
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, server_a) = in_memory_connection(
            Version::Draft18,
            |inner| inner,
            Lineage::first(true),
            to_router,
        )
        .await;
        let (event_sender, event_receiver) = session_events::channel();
        let client = Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            Some(Follow {
                reconnect: endpoint.clone(),
                url: URL.to_string(),
                connection_events,
            }),
            None,
            Span::current(),
        );
        let publisher = client.publisher();
        let publishing = tokio::spawn(async move {
            publisher
                .publish(
                    TrackNamespace::from(["ns"]),
                    "late".into(),
                    PublishOption::default(),
                )
                .await
        });
        let SessionEvent::Publish(held) = next_event(&server_a).await else {
            panic!("expected PUBLISH on the old server");
        };
        server_a.go_away(URL.to_string()).await.unwrap();
        let first_attempt = endpoint.attempt().await;
        accept_and_unsubscribe(&server_a, &held).await;
        let published = within(publishing).await.unwrap().unwrap();
        client_reads_from(&client, &server_a).await;
        let refusal = || SetupRejected {
            version: Version::Draft18,
            code: Version::Draft18.termination_code(TerminationErrorCode::Unauthorized),
            reason: String::new(),
        };

        // Act
        assert!(first_attempt.answer.send(Err(refusal().into())).is_ok());
        endpoint.fail(refusal()).await;

        // Assert
        expect_unsubscribed(&client, published.request_id()).await;
        assert_no_event(&client).await;
    }

    #[tokio::test]
    async fn a_draft14_publish_in_flight_at_go_away_ends_when_the_old_server_unsubscribes() {
        // Arrange
        let PublishInFlight {
            client,
            server_a,
            held,
            publishing,
            dialing_b,
        } = publish_in_flight_at_go_away("migration-late-draft14", Version::Draft14).await;

        // Act
        accept_and_unsubscribe(&server_a, &held).await;
        let published = within(publishing).await.unwrap().unwrap();

        // Assert
        expect_unsubscribed(&client, published.request_id()).await;
        let server_b = accept_dial(dialing_b).await;
        accept_namespace(&server_b).await;
        assert!(within(client.moved_past(0)).await);
        assert_no_event(&server_b).await;
    }

    #[tokio::test]
    async fn an_accepted_publish_the_move_has_sent_again_outlives_the_old_servers_unsubscribe() {
        // Arrange
        let (port_a, accept_a) = spawn_server("migration-accepted-resent-a", Version::Draft18);
        let (port_b, accept_b) = spawn_server("migration-accepted-resent-b", Version::Draft18);
        let client = connect(port_a, Version::Draft18).await;
        let server_a = accept_a.await.unwrap();
        let (published, accepted_a) = publish(&client, &server_a).await;
        server_a
            .go_away(format!("moqt://127.0.0.1:{port_b}"))
            .await
            .unwrap();
        let server_b = accept_b.await.unwrap();
        accept_namespace(&server_b).await;
        let SessionEvent::Publish(on_b) = next_event(&server_b).await else {
            panic!("expected carried PUBLISH");
        };

        // Act
        within(server_a.subscriber().unsubscribe(&accepted_a))
            .await
            .unwrap();
        client_reads_from(&client, &server_a).await;
        let accepted_b = within(on_b.ok(128, live_filter(server_b.version()), true))
            .await
            .unwrap();
        on_b.accept_data_receiver().await;
        assert!(within(client.moved_past(0)).await);
        let mut writer = TrackWriter::new(client.publisher().create_stream(&published), 0);
        writer
            .write_group(Bytes::from_static(b"on b"))
            .await
            .unwrap();

        // Assert
        assert_eq!(
            next_group_payload(&server_b, &accepted_b).await,
            Bytes::from_static(b"on b")
        );
        assert_no_event(&client).await;
    }

    #[tokio::test]
    async fn only_request_streams_carry_a_publish_accepted_before_go_away_and_then_unsubscribed() {
        for version in DRAFTS {
            // Arrange
            let (port_a, accept_a) = spawn_server("migration-accepted-unsubscribed-a", version);
            let (port_b, handshake_b) = spawn_native_server_handshake_offering(
                "migration-accepted-unsubscribed-b",
                &[version],
            );
            let client = connect(port_a, version).await;
            let server_a = accept_a.await.unwrap();
            let (published, accepted_a) = publish(&client, &server_a).await;
            server_a
                .go_away(format!("moqt://127.0.0.1:{port_b}"))
                .await
                .unwrap();
            let dialing_b = within(handshake_b).await.unwrap();

            // Act
            within(server_a.subscriber().unsubscribe(&accepted_a))
                .await
                .unwrap();
            if version == Version::Draft14 {
                expect_unsubscribed(&client, published.request_id()).await;
            } else {
                client_reads_from(&client, &server_a).await;
            }
            let server_b = accept_dial(dialing_b).await;
            accept_namespace(&server_b).await;
            if version != Version::Draft14 {
                accept_publish(&server_b).await;
            }

            // Assert
            assert!(within(client.moved_past(0)).await, "{version:?}");
            assert_no_event(&server_b).await;
            assert_no_event(&client).await;
        }
    }
}
