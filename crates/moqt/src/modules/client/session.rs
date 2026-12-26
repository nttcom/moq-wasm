use std::{sync::Arc, time::Duration};

use tokio::sync::mpsc;

use crate::{
    ClientConfig, Endpoint, RefreshToken, Session as MoqtSession, Subscriber,
    Subscription as MoqtSubscription, TerminationErrorCode, TokenClaimsReader, TokenKeeper,
    TrackName, TrackNamespace, TrackReader, TransferredBytes, TransportClose, TransportStats,
    Version,
    fetch::FetchOption,
    modules::{
        client::{
            announcement::Announcement,
            connect_error::ConnectError,
            event_handler::{EventHandler, HandlerId},
            event_loop_task::EventLoopTask,
            fetch::Fetch,
            namespace_watch::NamespaceWatch,
            request_error::{FetchError, RequestError},
            routes::Routes,
            subscription::Subscription,
            track_follower::TrackFollower,
            track_watch::TrackWatch,
            track_writer::TrackWriter,
        },
        executor,
        moqt::domains::{original_publisher::PublishTrackError, track_writer::DEFAULT_PRIORITY},
    },
    namespace::NamespaceInterest,
    object::{GroupOrder, Location},
    publish::{OriginalPublisher, Retention},
    subscribe::{FilterType, RangeFilters, SubscribeOption},
    wire::RequestKind,
};

#[cfg(not(target_arch = "wasm32"))]
type ClientTransport = crate::NATIVE;
#[cfg(target_arch = "wasm32")]
type ClientTransport = crate::BROWSER;

const DEFAULT_RETENTION: Duration = Duration::from_secs(60);

/// How `Session::subscribe` subscribes (draft-14 §9.7).
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeOptions {
    pub filter: FilterType,
    pub forward: bool,
    /// The Subscriber Priority (draft-14 §7.2): the relay sends a lower value
    /// first.
    pub priority: u8,
    /// The DELIVERY TIMEOUT (draft-14 §9.2.1.2): the relay stops sending an
    /// object this long after receiving it. `None` has every object sent.
    pub delivery_timeout: Option<Duration>,
    /// The RENDEZVOUS_TIMEOUT (draft-18 §10.2.6): how long the relay holds the
    /// SUBSCRIBE for a publisher to appear and answers TIMEOUT when none does.
    /// `None` sends no parameter, which asks for an immediate answer.
    /// Draft-14 has no such parameter and sends none.
    pub rendezvous_timeout: Option<Duration>,
    pub group_order: GroupOrder,
    /// The Range Filters (draft-23 §3.3.2): the relay sends an object only when
    /// every filter of one SetID passes it (the filters of a set are ANDed,
    /// the sets ORed). Keyframes only, for a thumbnail: Object ID `[0, 0]`.
    /// Only loud enough audio, `-L` dBov or louder: one filter on the LOC
    /// AUDIO_LEVEL property 0x0C with ranges `[0, L]` and `[0x80, 0x80 + L]`
    /// (the low 7 bits are the level, 0 loudest; 0x80 is the voice bit). A
    /// relay cannot read AUDIO_LEVEL on an end-to-end encrypted track.
    ///
    /// The request fails with `RequestFailure::RangeFiltersUnsupported`
    /// unless the peer allows as many ranges, which only draft-23 does;
    /// `Subscription::update_range_filters` changes them.
    pub range_filters: RangeFilters,
}

impl Default for SubscribeOptions {
    fn default() -> Self {
        let defaults = SubscribeOption::default();
        Self {
            filter: defaults.filter_type,
            forward: defaults.forward,
            priority: defaults.subscriber_priority,
            delivery_timeout: None,
            rendezvous_timeout: None,
            group_order: defaults.group_order,
            range_filters: defaults.range_filters,
        }
    }
}

/// How `Session::subscribe_group_start` and `Session::subscribe_current_group`
/// subscribe; their filter is Largest Object and their Forward State 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupStartOptions {
    pub priority: u8,
    pub delivery_timeout: Option<Duration>,
    /// As `SubscribeOptions::rendezvous_timeout`;
    /// `TrackWatch::accept_current_group` ignores it.
    pub rendezvous_timeout: Option<Duration>,
    pub group_order: GroupOrder,
    /// As `SubscribeOptions::range_filters`; the joined group passes them too.
    /// `TrackWatch::accept_current_group` takes none.
    pub range_filters: RangeFilters,
}

impl Default for GroupStartOptions {
    fn default() -> Self {
        let defaults = SubscribeOptions::default();
        Self {
            priority: defaults.priority,
            delivery_timeout: defaults.delivery_timeout,
            rendezvous_timeout: defaults.rendezvous_timeout,
            group_order: defaults.group_order,
            range_filters: defaults.range_filters,
        }
    }
}

impl GroupStartOptions {
    pub(super) fn subscribe_option(self) -> SubscribeOption {
        SubscribeOption {
            subscriber_priority: self.priority,
            delivery_timeout: self
                .delivery_timeout
                .map(|timeout| timeout.as_millis() as u64),
            rendezvous_timeout: self
                .rendezvous_timeout
                .map(|timeout| timeout.as_millis() as u64),
            group_order: self.group_order,
            range_filters: self.range_filters,
            ..SubscribeOption::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishTrackOptions {
    /// How long the cache keeps objects to answer FETCH; 60 s by default.
    pub retention: Retention,
    /// Also sends the track with PUBLISH (draft-14 §9.13); announce the
    /// namespace first.
    pub publish: bool,
    /// Sends each object in its own datagram (draft-14 §10.3) instead of on
    /// subgroup streams.
    pub datagram: bool,
    /// The Publisher Priority (draft-14 §7.1), 128 by default: among the
    /// session's tracks a lower value is sent first.
    pub priority: u8,
    /// Sends the track only while a subscription to it is in Forward State 1
    /// (draft-18 §10.10, draft-14 §5.1), as `TrackWriter::demand_change`
    /// reports; `false` by default. A PUBLISH then asks for Forward State 0.
    pub on_demand: bool,
}

impl Default for PublishTrackOptions {
    fn default() -> Self {
        Self {
            retention: Retention::For(DEFAULT_RETENTION),
            publish: false,
            datagram: false,
            priority: DEFAULT_PRIORITY,
            on_demand: false,
        }
    }
}

/// A client session. It reads
/// every event of the `moqt::Session` it wraps, and stops reading once it is
/// dropped or closed. GOAWAY and reconnection stay with `moqt::Session`.
pub struct Session {
    session: Arc<MoqtSession>,
    routes: Arc<Routes>,
    event_loop: EventLoopTask,
}

impl Session {
    /// Takes over `session`'s events. Natively, call it inside a tokio
    /// runtime: it spawns the event loop there.
    // On wasm32 the browser session is !Send, but wasm32 runs on one thread.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub fn new(session: MoqtSession) -> Self {
        let session = Arc::new(session);
        let routes = Arc::new(Routes::default());
        let event_loop = EventLoopTask::run(session.clone(), routes.clone());
        Self {
            session,
            routes,
            event_loop,
        }
    }

    /// Connects to `url` (`moqt://` for raw QUIC, `https://` for
    /// WebTransport, `wss://` for WebSocket) on an endpoint of its own; in a
    /// browser, over WebTransport with the WebSocket fallback.
    pub async fn connect(url: &str, config: &ClientConfig) -> Result<Self, ConnectError> {
        let session = async {
            let endpoint = Endpoint::<ClientTransport>::create_client(config)?;
            endpoint.connect(url).await?.await
        }
        .await
        .map_err(ConnectError::new)?;
        Ok(Self::new(session))
    }

    #[cfg(test)]
    pub(crate) fn moqt_session(&self) -> &Arc<MoqtSession> {
        &self.session
    }

    #[cfg(test)]
    pub(super) fn routes(&self) -> &Arc<Routes> {
        &self.routes
    }

    #[cfg(test)]
    pub(super) fn stop_event_loop(&self) {
        self.event_loop.stop();
    }

    /// Low-level subscriptions for readers that need wire options or raw
    /// objects. Keep this session alive to drive the connection and dispatch
    /// events. For automatic cleanup on drop, use [`Self::subscribe`].
    pub fn subscriber(&self) -> Subscriber {
        self.session.subscriber()
    }

    pub fn original_publisher(&self) -> &OriginalPublisher {
        &self.routes.origin
    }

    /// Hands the session's events to `handler` before the `OriginalPublisher`, after
    /// the handlers added earlier, until the session ends.
    pub fn add_handler(&self, handler: Arc<dyn EventHandler>) -> HandlerId {
        self.routes.add_handler(handler)
    }

    pub fn remove_handler(&self, id: HandlerId) {
        self.routes.remove_handler(id);
    }

    /// SUBSCRIBE (draft-14 §9.7).
    pub async fn subscribe(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        options: SubscribeOptions,
    ) -> Result<Subscription, RequestError> {
        let option = SubscribeOption {
            filter_type: options.filter,
            forward: options.forward,
            ..GroupStartOptions {
                priority: options.priority,
                delivery_timeout: options.delivery_timeout,
                rendezvous_timeout: options.rendezvous_timeout,
                group_order: options.group_order,
                range_filters: options.range_filters,
            }
            .subscribe_option()
        };
        let namespace = TrackNamespace::from_fields(namespace);
        let subscription = self
            .subscriber()
            .subscribe(namespace, TrackName::from(track.as_ref()), option)
            .await
            .map_err(RequestError::of(RequestKind::Subscribe))?;
        Ok(self.subscription(subscription, None))
    }

    /// Subscribes and reads the group the largest object is in from its
    /// first object, through a Joining FETCH (draft-14 §9.16.2).
    pub async fn subscribe_current_group(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        options: GroupStartOptions,
    ) -> Result<Subscription, RequestError> {
        let namespace = TrackNamespace::from_fields(namespace);
        let (subscription, reader) = self
            .subscriber()
            .subscribe_current_group(
                namespace,
                TrackName::from(track.as_ref()),
                options.subscribe_option(),
            )
            .await
            .map_err(RequestError::of(RequestKind::Subscribe))?;
        Ok(self.subscription(subscription, Some(reader)))
    }

    /// Subscribe from group start (draft-18 §5.1.3.1): joins the current group via Joining `FETCH`,
    /// or sends `NEW_GROUP_REQUEST` (§10.2.13) when a dynamic-group track's largest object ID is >= `new_group_after`.
    pub async fn subscribe_group_start(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        new_group_after: u64,
        options: GroupStartOptions,
    ) -> Result<Subscription, RequestError> {
        let namespace = TrackNamespace::from_fields(namespace);
        let (subscription, reader) = self
            .subscriber()
            .subscribe_group_start(
                namespace,
                TrackName::from(track.as_ref()),
                new_group_after,
                options.subscribe_option(),
            )
            .await
            .map_err(RequestError::of(RequestKind::Subscribe))?;
        Ok(self.subscription(subscription, Some(reader)))
    }

    fn subscription(
        &self,
        subscription: MoqtSubscription,
        reader: Option<TrackReader>,
    ) -> Subscription {
        Subscription::new(self.session.clone(), subscription, reader)
    }

    /// A Standalone FETCH (draft-14 §9.16.1). `end`'s object is the last
    /// object plus 1, and 0 means the whole group. Returns once the response
    /// stream has arrived.
    pub async fn fetch(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        start: Location,
        end: Location,
    ) -> Result<Fetch, FetchError> {
        self.fetch_filtered(namespace, track, start, end, RangeFilters::default())
            .await
    }

    /// `fetch` of only the objects that pass `range_filters`
    /// (`SubscribeOptions::range_filters`).
    pub async fn fetch_filtered(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        start: Location,
        end: Location,
        range_filters: RangeFilters,
    ) -> Result<Fetch, FetchError> {
        let namespace = TrackNamespace::from_fields(namespace);
        let mut subscriber = self.subscriber();
        let handle = subscriber
            .fetch(
                namespace,
                TrackName::from(track.as_ref()),
                start,
                end,
                FetchOption {
                    range_filters,
                    ..FetchOption::default()
                },
            )
            .await
            .map_err(RequestError::of(RequestKind::Fetch))?;
        let receiver = subscriber
            .accept_fetch_receiver(&handle)
            .await
            .map_err(FetchError::Stream)?;
        Ok(Fetch::new(receiver))
    }

    /// TRACK_STATUS (draft-14 §9.20): the track's largest location, or
    /// `None` while it has none.
    pub async fn track_status(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
    ) -> Result<Option<Location>, RequestError> {
        let namespace = TrackNamespace::from_fields(namespace);
        let status = self
            .subscriber()
            .track_status(namespace, TrackName::from(track.as_ref()), Vec::new())
            .await
            .map_err(RequestError::of(RequestKind::TrackStatus))?;
        Ok(status.content_exists.largest())
    }

    /// `SUBSCRIBE_NAMESPACE` (draft-14 §9.28) for namespaces under `prefix`.
    /// Fails on rejection (e.g. `NAMESPACE_PREFIX_OVERLAP` with another `watch_namespaces`, `watch_tracks`, or `follow_track` on this session).
    pub async fn watch_namespaces(
        &self,
        prefix: &[impl AsRef<[u8]>],
    ) -> Result<NamespaceWatch, RequestError> {
        let prefix = self.prefix_to_subscribe(prefix).await;
        let events = self.routes.watchers.watch(prefix.clone());
        self.subscribe_namespace(prefix.clone(), NamespaceInterest::Namespaces)
            .await?;
        Ok(NamespaceWatch::new(
            self.session.clone(),
            self.routes.clone(),
            prefix,
            events,
        ))
    }

    /// `SUBSCRIBE_NAMESPACE` (draft-14 §9.28) for namespaces and tracks under `prefix`: reports each namespace and hands over each matching `PUBLISH`, which nothing else on the session then sees.
    /// Fails on rejection (e.g. `NAMESPACE_PREFIX_OVERLAP` with another `watch_namespaces`, `watch_tracks`, or `follow_track` on this session).
    pub async fn watch_tracks(
        &self,
        prefix: &[impl AsRef<[u8]>],
    ) -> Result<TrackWatch, RequestError> {
        let prefix = self.prefix_to_subscribe(prefix).await;
        let watch = TrackWatch::new(self.session.clone(), self.routes.clone(), prefix.clone());
        self.subscribe_namespace(prefix, NamespaceInterest::NamespacesAndTracks)
            .await?;
        Ok(watch)
    }

    /// Follows `track` in `namespace` as peers publish it one after another,
    /// through a SUBSCRIBE_NAMESPACE (draft-14 §9.28) for the namespace and
    /// its tracks; see `TrackFollower`. Fails when the SUBSCRIBE_NAMESPACE
    /// is rejected, as one whose namespace overlaps another
    /// `watch_namespaces`, `watch_tracks` or `follow_track` of this session
    /// is (NAMESPACE_PREFIX_OVERLAP): one session follows one track per
    /// namespace.
    pub async fn follow_track(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
    ) -> Result<TrackFollower, RequestError> {
        let namespace = self.prefix_to_subscribe(namespace).await;
        let announcements = self.routes.watchers.watch(namespace.clone());
        let follower = TrackFollower::new(
            self.session.clone(),
            self.routes.clone(),
            namespace.clone(),
            TrackName::from(track.as_ref()),
            announcements,
        );
        self.subscribe_namespace(namespace, NamespaceInterest::NamespacesAndTracks)
            .await?;
        Ok(follower)
    }

    async fn prefix_to_subscribe(&self, prefix: &[impl AsRef<[u8]>]) -> TrackNamespace {
        let prefix = TrackNamespace::from_fields(prefix);
        self.routes.wait_unsubscribed(&prefix).await;
        prefix
    }

    async fn subscribe_namespace(
        &self,
        prefix: TrackNamespace,
        interest: NamespaceInterest,
    ) -> Result<(), RequestError> {
        self.subscriber()
            .subscribe_namespace(prefix, interest)
            .await
            .map_err(RequestError::of(RequestKind::SubscribeNamespace))
    }

    /// PUBLISH_NAMESPACE (draft-14 §9.23).
    pub async fn announce(
        &self,
        namespace: &[impl AsRef<[u8]>],
    ) -> Result<Announcement, RequestError> {
        let namespace = TrackNamespace::from_fields(namespace);
        self.session
            .publisher()
            .publish_namespace(namespace.clone())
            .await
            .map_err(RequestError::of(RequestKind::PublishNamespace))?;
        Ok(Announcement::new(self.session.clone(), namespace))
    }

    /// PUBLISH_NAMESPACE_DONE (draft-14 §9.26) for `namespace`, also one this
    /// session announced other than with `announce`, as through a
    /// `broadcast::Broadcast`.
    pub async fn unannounce(&self, namespace: &[impl AsRef<[u8]>]) -> anyhow::Result<()> {
        let namespace = TrackNamespace::from_fields(namespace);
        self.session
            .publisher()
            .publish_namespace_done(namespace)
            .await
    }

    /// Whether this session announced `namespace` and has not withdrawn it;
    /// see `moqt::Session::publishes_namespace`. A relay echoes such a
    /// namespace to this session's own `watch_namespaces`.
    pub fn announces(&self, namespace: &[impl AsRef<[u8]>]) -> bool {
        self.session
            .publishes_namespace(&TrackNamespace::from_fields(namespace))
    }

    /// Registers a track to publish, whose group ids start at the wall-clock
    /// time in µs, so a later run of the same publisher does not reuse a
    /// location the relay still caches. A track registered again keeps its
    /// objects and its retention, so registering it with another `retention`,
    /// or with the other `datagram` once it has an object, fails with
    /// `PublishTrackError::OtherRetention` or `OtherDelivery` and changes
    /// nothing. Also fails when the PUBLISH fails, with
    /// `PublishTrackError::Request`.
    pub async fn publish_track(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
        options: PublishTrackOptions,
    ) -> Result<TrackWriter, PublishTrackError> {
        let namespace = TrackNamespace::from_fields(namespace);
        let track = TrackName::from(track.as_ref());
        let origin = &self.routes.origin;
        origin
            .ensure_track(
                &namespace,
                &track,
                executor::system_time().as_micros() as u64,
                options.retention,
            )
            .await?;
        origin
            .set_delivery(&namespace, &track, options.datagram)
            .await?;
        origin
            .set_publisher_priority(&namespace, &track, options.priority)
            .await
            .map_err(PublishTrackError::Other)?;
        let demand_receiver = if options.on_demand {
            let (demand_sender, demand_receiver) = mpsc::unbounded_channel();
            origin
                .publish_on_demand(&namespace, &track, demand_sender)
                .await
                .map_err(PublishTrackError::Other)?;
            Some(demand_receiver)
        } else {
            None
        };
        if options.publish {
            origin.publish(&self.session, &namespace, &track).await?;
        }
        Ok(TrackWriter::new(
            self.routes.clone(),
            namespace,
            track,
            demand_receiver,
        ))
    }

    /// PUBLISH (draft-14 §9.13) of a track the `original_publisher` holds,
    /// as `PublishTrackOptions::publish` sends; see
    /// `OriginalPublisher::publish`.
    pub async fn publish(
        &self,
        namespace: &[impl AsRef<[u8]>],
        track: impl AsRef<[u8]>,
    ) -> Result<(), PublishTrackError> {
        self.routes
            .origin
            .publish(
                &self.session,
                &TrackNamespace::from_fields(namespace),
                &TrackName::from(track.as_ref()),
            )
            .await
    }

    /// Sends `token` to the relay as the session's new token; see
    /// [`crate::Session::refresh_token`].
    pub async fn refresh_token(
        &self,
        token: String,
        read_claims: TokenClaimsReader,
    ) -> anyhow::Result<()> {
        self.session.refresh_token(token, read_claims).await
    }

    /// Refreshes the session's token before it expires, until the returned
    /// keeper is dropped; see `TokenKeeper`.
    pub fn keep_token_fresh(
        &self,
        refresh: RefreshToken,
        read_claims: TokenClaimsReader,
    ) -> anyhow::Result<TokenKeeper> {
        TokenKeeper::run(self.session.clone(), refresh, read_claims)
    }

    pub fn transferred_bytes(&self) -> TransferredBytes {
        self.session.transferred_bytes()
    }

    /// The current connection's path; a migration starts it over.
    pub fn transport_stats(&self) -> TransportStats {
        self.session.transport_stats()
    }

    /// 0 on the first connection, then one more each time the session moved
    /// to the connection a GOAWAY named.
    pub fn connection_generation(&self) -> u64 {
        self.session.connection_generation()
    }

    /// Resolves `true` once the session runs on a connection later than
    /// `generation` (from `connection_generation`), and `false` once it will
    /// not move again. Stays pending on a session that does not follow
    /// GOAWAY (`ClientConfig::follow_go_away`).
    pub async fn moved_past(&self, generation: u64) -> bool {
        self.session.moved_past(generation).await
    }

    pub fn url_scheme(&self) -> &'static str {
        self.session.url_scheme()
    }

    pub fn version(&self) -> Version {
        self.session.version()
    }

    /// Resolves once the session's last connection has closed.
    pub fn closed(&self) -> impl Future<Output = TransportClose> + use<> {
        let session = self.session.clone();
        async move { session.closed().await }
    }

    /// Stops answering the peer, ends every namespace watch, `done` and
    /// `next_subscriber`, and closes the session with NO_ERROR, as
    /// `moqt::Session::close` does.
    pub async fn close(&self) {
        self.event_loop.stop();
        self.routes.end();
        self.session.close().await;
    }

    /// `close` without waiting: closes the session at once with `code` and
    /// `reason` (draft-14 §3.4), dropping what the peer has not acknowledged.
    pub fn close_with_error(&self, code: TerminationErrorCode, reason: &str) {
        self.event_loop.stop();
        self.routes.end();
        self.session.close_with_error(code, reason);
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::FutureExt;

    use super::*;
    use crate::{
        Redirect, RequestErrorCode, SessionEvent, TerminationErrorCode, TokenClaims, Version,
        client::{GroupReadError, PublishTrackError, SubscriptionEvent},
        modules::{
            client::subscription::ReceivedObject,
            test_support::{
                DRAFTS, TEST_VERSIONS, connect_sessions_from, connected_client_sessions,
                connected_sessions, connected_sessions_advertising, data_receiver,
                insecure_client_config, native_client_with_config, next_datagram, next_event,
                next_subgroup, object_with_extensions, spawn_native_server,
                spawn_native_server_handshake_offering, spawn_native_server_offering, within,
            },
        },
        namespace::NamespaceEvent,
        object::{
            DataReceiver, DataStreamResetCode, ExtensionHeaders, ForwardingPreference, Subgroup,
        },
        publish::PublishDoneCode,
        subscribe::{FilterTarget, RangeFilter, RangeFilters},
    };

    const NAMESPACE: &[&str] = &["room", "alice"];

    const DATAGRAM: PublishTrackOptions = PublishTrackOptions {
        retention: Retention::For(DEFAULT_RETENTION),
        publish: false,
        datagram: true,
        priority: DEFAULT_PRIORITY,
        on_demand: false,
    };

    async fn data_of(client: &Session, track: &str) -> DataReceiver {
        let session = client.moqt_session();
        let option = SubscribeOption {
            filter_type: FilterType::NextGroupStart,
            ..SubscribeOption::default()
        };
        let subscription = within(session.subscriber().subscribe(
            TrackNamespace::from(NAMESPACE),
            TrackName::from(track),
            option,
        ))
        .await
        .unwrap();
        data_receiver(session, &subscription).await
    }

    async fn write_new_group(writer: &TrackWriter, payload: &'static [u8]) {
        writer
            .write(
                Bytes::from_static(payload),
                true,
                ExtensionHeaders::default(),
            )
            .await
            .unwrap();
    }

    fn assert_send_sync<T: Send + Sync>(_: &T) {}

    fn assert_send<T: Send>(_: T) {}

    #[test]
    fn group_start_options_send_the_rendezvous_timeout_in_milliseconds() {
        // Arrange
        let range_filters = keyframes();
        let options = GroupStartOptions {
            rendezvous_timeout: Some(Duration::from_secs(5)),
            range_filters: range_filters.clone(),
            ..GroupStartOptions::default()
        };

        // Act
        let option = options.subscribe_option();

        // Assert
        assert_eq!(option.rendezvous_timeout, Some(5_000));
        assert_eq!(option.range_filters, range_filters);
    }

    fn keyframes() -> RangeFilters {
        let filter =
            RangeFilter::new(0, FilterTarget::ObjectId, std::iter::once(0..=0).collect()).unwrap();
        RangeFilters::new(vec![filter]).unwrap()
    }

    #[tokio::test]
    async fn range_filters_given_to_a_fetch_and_to_an_update_reach_the_publisher() {
        // Arrange: a publisher that allows filters
        let (client, server) =
            connected_sessions_advertising("client-range-filters", Version::Draft23, 0, 4).await;
        let client = Session::new(client);
        let location = Location {
            group_id: 0,
            object_id: 0,
        };

        // Act: a filtered FETCH, which the publisher rejects
        let (_failed, fetched) = tokio::join!(
            within(client.fetch_filtered(NAMESPACE, "chat", location, location, keyframes())),
            async {
                let SessionEvent::Fetch(handler) = next_event(&server).await else {
                    panic!("expected the FETCH");
                };
                let filters = handler.fetch.range_filters.clone();
                handler
                    .error(RequestErrorCode::NoObjects, String::new())
                    .await
                    .unwrap();
                filters
            }
        );

        // Act: an update of an unfiltered subscription
        let (subscription, ()) = tokio::join!(
            within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default())),
            async {
                let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                    panic!("expected the SUBSCRIBE");
                };
                handler
                    .ok(0, crate::object::ContentExists::False)
                    .await
                    .unwrap();
            }
        );
        let subscription = subscription.unwrap();
        let (updated, update) = tokio::join!(
            within(subscription.update_range_filters(keyframes())),
            async {
                let SessionEvent::SubscribeUpdate(handler) = next_event(&server).await else {
                    panic!("expected the REQUEST_UPDATE");
                };
                let update = handler.range_filter_update().clone();
                let _ = handler.ok(None);
                update
            }
        );

        // Assert
        updated.unwrap();
        let mut in_force = RangeFilters::default();
        in_force.apply(update);
        assert_eq!(fetched, keyframes());
        assert_eq!(in_force, keyframes());
    }

    #[tokio::test]
    async fn done_resolves_to_the_publish_done_that_ends_the_track() {
        // Arrange
        let (client, server) = connected_client_sessions("client-publish-done").await;
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act
        within(
            server
                .original_publisher()
                .end_track(&TrackNamespace::from(NAMESPACE), &TrackName::from("chat")),
        )
        .await
        .unwrap();
        let done = within(subscription.done()).await;

        // Assert
        assert_eq!(
            done.map(|done| done.code),
            Some(PublishDoneCode::TrackEnded)
        );
    }

    const ON_DEMAND: PublishTrackOptions = PublishTrackOptions {
        retention: Retention::For(DEFAULT_RETENTION),
        publish: false,
        datagram: false,
        priority: DEFAULT_PRIORITY,
        on_demand: true,
    };

    #[tokio::test]
    async fn demand_change_follows_a_subscription_from_subscribe_to_unsubscribe() {
        // Arrange
        let (client, server) = connected_client_sessions("client-demand-change").await;
        let writer = server
            .publish_track(NAMESPACE, "audio_ja", ON_DEMAND)
            .await
            .unwrap();
        let unwanted = within(writer.demand_change()).await.unwrap();

        // Act
        let subscription =
            within(client.subscribe(NAMESPACE, "audio_ja", SubscribeOptions::default()))
                .await
                .unwrap();
        let subscribed = within(writer.demand_change()).await.unwrap();
        within(subscription.close()).await.unwrap();
        let unsubscribed = within(writer.demand_change()).await.unwrap();

        // Assert
        assert_eq!([unwanted, subscribed, unsubscribed], [false, true, false]);
    }

    #[tokio::test]
    async fn end_sends_publish_done_and_a_later_publish_track_serves_a_new_subscribe() {
        // Arrange
        let (client, server) = connected_client_sessions("client-track-end").await;
        let writer = server
            .publish_track(NAMESPACE, "audio_ja", ON_DEMAND)
            .await
            .unwrap();
        let ended = within(client.subscribe(NAMESPACE, "audio_ja", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act
        within(writer.end()).await.unwrap();
        let done = within(ended.done()).await;
        let ended_demand = within(writer.demand_change()).await;
        let writer = server
            .publish_track(NAMESPACE, "audio_ja", ON_DEMAND)
            .await
            .unwrap();
        let unwanted = within(writer.demand_change()).await.unwrap();
        let resubscribed =
            within(client.subscribe(NAMESPACE, "audio_ja", SubscribeOptions::default())).await;
        let wanted = within(writer.demand_change()).await.unwrap();

        // Assert
        assert_eq!(
            done.map(|done| done.code),
            Some(PublishDoneCode::TrackEnded)
        );
        assert!(ended_demand.is_err());
        assert!(resubscribed.is_ok());
        assert_eq!([unwanted, wanted], [false, true]);
    }

    #[tokio::test]
    async fn done_resolves_to_a_publish_done_routed_before_the_subscription_was_wrapped() {
        // Arrange
        let (client, server) = connected_client_sessions("client-done-before-wrap").await;
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscriber().subscribe(
            TrackNamespace::from(NAMESPACE),
            TrackName::from("chat"),
            SubscribeOption::default(),
        ))
        .await
        .unwrap();
        within(
            server
                .original_publisher()
                .end_track(&TrackNamespace::from(NAMESPACE), &TrackName::from("chat")),
        )
        .await
        .unwrap();
        let missing =
            within(server.subscribe(NAMESPACE, "missing", SubscribeOptions::default())).await;
        assert!(missing.is_err());

        // Act
        let subscription = client.subscription(subscription, None);
        let done = within(subscription.done()).await;

        // Assert
        assert_eq!(
            done.map(|done| done.code),
            Some(PublishDoneCode::TrackEnded)
        );
    }

    #[tokio::test]
    async fn done_resolves_to_none_once_the_session_ends() {
        // Arrange
        let (client, server) = connected_client_sessions("client-done-session-end").await;
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act
        server.close().await;
        let done = within(subscription.done()).await;

        // Assert
        assert_eq!(done, None);
    }

    #[tokio::test]
    async fn the_session_and_what_it_returns_can_be_used_from_other_threads() {
        // Arrange
        let (client, server) = connected_client_sessions("client-send-sync").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act / Assert: compiles only when the types and futures are Send (+ Sync), and `done` outlives its subscription
        assert_send_sync(&client);
        assert_send_sync(&writer);
        assert_send_sync(&subscription);
        let namespace = vec!["room".to_string()];
        assert_send(client.subscribe(&namespace, "chat", SubscribeOptions::default()));
        assert_send(client.watch_namespaces(&namespace));
        assert_send(client.publish_track(&namespace, "t", PublishTrackOptions::default()));
        assert_send(subscription.next());
        assert_send(writer.write(Bytes::new(), true, ExtensionHeaders::default()));
        let done = subscription.done();
        drop(subscription);
        assert_send(done);
    }

    #[tokio::test]
    async fn a_datagram_track_published_again_after_it_ended_still_sends_datagrams() {
        // Arrange
        let (client, server) = connected_client_sessions("client-datagram-again").await;
        let writer = server
            .publish_track(NAMESPACE, "cursor", DATAGRAM)
            .await
            .unwrap();
        write_new_group(&writer, b"a").await;
        within(
            server
                .original_publisher()
                .end_track(&TrackNamespace::from(NAMESPACE), &TrackName::from("cursor")),
        )
        .await
        .unwrap();

        // Act
        let writer = server
            .publish_track(NAMESPACE, "cursor", DATAGRAM)
            .await
            .unwrap();
        let mut receiver = data_of(&client, "cursor").await;
        write_new_group(&writer, b"b").await;
        let object = within(next_datagram(&mut receiver)).await;

        // Assert
        assert_eq!(object.forwarding, ForwardingPreference::Datagram);
        assert_eq!(object.payload, Bytes::from_static(b"b"));
    }

    #[tokio::test]
    async fn a_datagram_track_published_again_on_streams_is_refused() {
        // Arrange
        let (_client, server) = connected_client_sessions("client-datagram-to-streams").await;
        let writer = server
            .publish_track(NAMESPACE, "cursor", DATAGRAM)
            .await
            .unwrap();
        write_new_group(&writer, b"a").await;
        within(
            server
                .original_publisher()
                .end_track(&TrackNamespace::from(NAMESPACE), &TrackName::from("cursor")),
        )
        .await
        .unwrap();

        // Act
        let refused = server
            .publish_track(NAMESPACE, "cursor", PublishTrackOptions::default())
            .await;

        // Assert
        let Err(error) = refused else {
            panic!("expected the registration to be refused");
        };
        assert!(
            matches!(
                error,
                PublishTrackError::OtherDelivery { datagram: true, .. }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_track_registered_again_with_another_retention_is_refused() {
        // Arrange
        let (_client, server) = connected_client_sessions("client-other-retention").await;
        let _writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let newest_only = PublishTrackOptions {
            retention: Retention::NewestOnly,
            ..PublishTrackOptions::default()
        };

        // Act
        let refused = server.publish_track(NAMESPACE, "chat", newest_only).await;
        let again = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await;

        // Assert: the track keeps the retention it was registered with
        let Err(error) = refused else {
            panic!("expected the registration to be refused");
        };
        assert!(
            matches!(
                error,
                PublishTrackError::OtherRetention {
                    retention: Retention::For(DEFAULT_RETENTION),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(again.is_ok(), "{:?}", again.err());
    }

    #[tokio::test]
    async fn a_refused_registration_leaves_the_publisher_priority_unchanged() {
        // Arrange
        let (client, server) = connected_client_sessions("client-refused-priority").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        write_new_group(&writer, b"a").await;

        // Act
        let refused = server
            .publish_track(
                NAMESPACE,
                "chat",
                PublishTrackOptions {
                    priority: 7,
                    ..DATAGRAM
                },
            )
            .await;
        let mut receiver = data_of(&client, "chat").await;
        write_new_group(&writer, b"b").await;
        let mut stream = within(next_subgroup(&mut receiver)).await;
        let header = within(stream.receive()).await.unwrap();

        // Assert
        assert!(refused.is_err());
        let Some(Subgroup::Header(header)) = header else {
            panic!("expected a subgroup header, got {header:?}");
        };
        assert_eq!(header.publisher_priority, DEFAULT_PRIORITY);
    }

    #[tokio::test]
    async fn connect_opens_a_session_that_closes_with_no_error() {
        // Arrange
        let (port, accept) = spawn_native_server("client-connect");

        // Act
        let session = within(Session::connect(
            &format!("moqt://127.0.0.1:{port}"),
            &ClientConfig {
                versions: TEST_VERSIONS.to_vec(),
                ..insecure_client_config()
            },
        ))
        .await
        .unwrap();
        let server = within(accept).await.unwrap();
        within(session.close()).await;

        // Assert
        assert_eq!(within(server.closed()).await.code, Some(0));
    }

    #[tokio::test]
    async fn version_reports_the_negotiated_version() {
        for version in DRAFTS {
            // Arrange: the client offers both drafts and the server takes one
            let (port, accept) =
                spawn_native_server_offering(&format!("client-version-{version:?}"), &[version]);
            let endpoint = native_client_with_config(ClientConfig {
                versions: DRAFTS.into_iter().collect(),
                ..insecure_client_config()
            });
            let (client, server) = within(connect_sessions_from(
                &endpoint,
                &format!("moqt://127.0.0.1:{port}"),
                accept,
            ))
            .await
            .unwrap();
            let client = Session::new(client);
            let server = Session::new(server);

            // Act / Assert
            assert_eq!(client.version(), version);
            assert_eq!(server.version(), version);
        }
    }

    #[tokio::test]
    async fn a_received_object_carries_the_publisher_priority() {
        for version in DRAFTS {
            for datagram in [false, true] {
                // Arrange
                let (client, server) = connected_sessions("client-priority", version).await;
                let client = Session::new(client);
                let server = Session::new(server);
                let writer = server
                    .publish_track(
                        NAMESPACE,
                        "chat",
                        PublishTrackOptions {
                            datagram,
                            priority: 42,
                            ..PublishTrackOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                let subscription =
                    within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
                        .await
                        .unwrap();

                // Act
                within(writer.write(Bytes::from_static(b"o0"), true, ExtensionHeaders::default()))
                    .await
                    .unwrap();
                let object = within(subscription.next()).await.unwrap().unwrap();

                // Assert
                assert_eq!(
                    object.publisher_priority, 42,
                    "{version:?}, datagram: {datagram}"
                );
            }
        }
    }

    async fn connect_refused_with(version: Version, code: TerminationErrorCode) -> ConnectError {
        let (port, accept) = spawn_native_server_handshake_offering(
            &format!("client-connect-refused-{version:?}-{code:?}"),
            &[version],
        );
        let connecting = tokio::spawn(async move {
            let config = ClientConfig {
                versions: vec![version],
                ..insecure_client_config()
            };
            Session::connect(&format!("moqt://127.0.0.1:{port}"), &config).await
        });
        within(accept).await.unwrap().reject(code, "refused").await;
        let Err(error) = within(connecting).await.unwrap() else {
            panic!("the server refused the session");
        };
        error
    }

    #[tokio::test]
    async fn connect_tells_a_refused_token_apart_from_other_refusals() {
        for version in DRAFTS {
            // Act
            let unauthorized =
                connect_refused_with(version, TerminationErrorCode::Unauthorized).await;
            let expired =
                connect_refused_with(version, TerminationErrorCode::ExpiredAuthToken).await;
            let internal = connect_refused_with(version, TerminationErrorCode::InternalError).await;

            // Assert
            assert!(
                matches!(unauthorized, ConnectError::Unauthorized(_)),
                "{unauthorized:#}"
            );
            assert!(
                matches!(expired, ConnectError::Unauthorized(_)),
                "{expired:#}"
            );
            assert!(matches!(internal, ConnectError::Other(_)), "{internal:#}");
        }
    }

    #[tokio::test]
    async fn a_subscription_reads_what_the_peer_s_track_writer_writes() {
        // Arrange
        let (client, server) = connected_client_sessions("client-subscribe").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let extension_headers = object_with_extensions().extension_headers;

        // Act
        let group_id = writer
            .write(Bytes::from_static(b"o0"), true, extension_headers.clone())
            .await
            .unwrap();
        let object = within(subscription.next()).await.unwrap().unwrap();

        // Assert
        assert_eq!(
            object,
            ReceivedObject {
                group_id: group_id.unwrap(),
                subgroup_id: 0,
                object_id: 0,
                publisher_priority: DEFAULT_PRIORITY,
                status: None,
                payload: Bytes::from_static(b"o0"),
                extension_headers,
            }
        );
        assert_eq!(subscription.largest(), None);
    }

    #[tokio::test]
    async fn next_event_yields_the_end_of_group_a_new_group_writes() {
        // Arrange
        let (client, server) = connected_client_sessions("client-end-of-group").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let first = writer
            .write(Bytes::from_static(b"o0"), true, ExtensionHeaders::default())
            .await
            .unwrap()
            .unwrap();

        // Act: the next group ends the first with an End of Group status object
        writer
            .write(Bytes::from_static(b"o1"), true, ExtensionHeaders::default())
            .await
            .unwrap();
        let mut events = Vec::new();
        for _ in 0..3 {
            events.push(within(subscription.next_event()).await.unwrap().unwrap());
        }

        // Assert
        assert!(events.contains(&SubscriptionEvent::EndOfGroup {
            group_id: first,
            subgroup_id: 0,
            object_id: 1,
        }));
    }

    #[tokio::test]
    async fn a_group_written_just_before_the_session_closes_reaches_the_peer() {
        // Arrange: larger than the stream's flow control window, so most of it is
        // still unsent when `write_group` returns
        let (client, server) = connected_client_sessions("client-close-after-write").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let payload = Bytes::from(vec![7u8; 8 * 1024 * 1024]);
        let reading = tokio::spawn(async move { subscription.next().await });

        // Act
        within(writer.write_group(payload.clone())).await.unwrap();
        within(server.close()).await;
        let object = within(reading).await.unwrap().unwrap().unwrap();

        // Assert
        assert_eq!(object.payload.len(), payload.len());
    }

    #[tokio::test]
    async fn a_subscription_read_by_group_yields_each_subgroup_stream() {
        // Arrange
        let (client, server) = connected_client_sessions("client-groups").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act
        let group_id = writer
            .write_group(Bytes::from_static(b"catalog"))
            .await
            .unwrap();
        let group = within(subscription.next_group()).await.unwrap().unwrap();
        let object = within(group.next()).await.unwrap().unwrap();

        // Assert
        assert_eq!(Some(group.group_id()), group_id);
        assert_eq!(object.payload, Bytes::from_static(b"catalog"));
        assert!(subscription.next().await.is_err());
    }

    #[tokio::test]
    async fn a_read_by_group_fails_at_once_while_a_read_by_object_waits() {
        // Arrange: nothing is written, so the read by object waits
        let (client, server) = connected_client_sessions("client-group-while-object-waits").await;
        let _writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let mut waiting = pin!(subscription.next());
        assert!(waiting.as_mut().now_or_never().is_none());

        // Act
        let by_group = subscription.next_group().now_or_never();

        // Assert
        assert_eq!(
            by_group.map(|result| result
                .map(|group| group.map(|group| group.group_id()))
                .map_err(|error| error.to_string())),
            Some(Err("the subscription is read by object".to_string()))
        );
    }

    #[tokio::test]
    async fn a_read_by_object_fails_at_once_while_a_read_by_group_waits() {
        // Arrange: nothing is written, so the read by group waits
        let (client, server) = connected_client_sessions("client-object-while-group-waits").await;
        let _writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let mut waiting = pin!(subscription.next_group());
        assert!(waiting.as_mut().now_or_never().is_none());

        // Act
        let by_object = subscription.next().now_or_never();

        // Assert
        assert_eq!(
            by_object.map(|result| result.map_err(|error| error.to_string())),
            Some(Err("the subscription is read by group".to_string()))
        );
    }

    #[tokio::test]
    async fn a_group_reset_by_the_publisher_fails_with_its_code() {
        // Arrange
        let (client, server) = connected_client_sessions("client-group-reset").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        writer
            .write(Bytes::from_static(b"o0"), true, ExtensionHeaders::default())
            .await
            .unwrap();
        let group = within(subscription.next_group()).await.unwrap().unwrap();
        within(group.next()).await.unwrap().unwrap();

        // Act: UNSUBSCRIBE has the publisher reset the open group (draft-14 §10.4.3)
        within(subscription.close()).await.unwrap();
        let result = within(group.next()).await;

        // Assert
        assert!(
            matches!(
                result,
                Err(GroupReadError::Reset(DataStreamResetCode::Cancelled))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_subscription_read_by_event_reports_a_reset_group() {
        // Arrange
        let (client, server) = connected_client_sessions("client-event-reset").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let group_id = writer
            .write(Bytes::from_static(b"o0"), true, ExtensionHeaders::default())
            .await
            .unwrap()
            .unwrap();
        let Some(SubscriptionEvent::Object(_)) = within(subscription.next_event()).await.unwrap()
        else {
            panic!("expected the first object");
        };

        // Act: UNSUBSCRIBE has the publisher reset the open group (draft-14 §10.4.3)
        within(subscription.close()).await.unwrap();
        let event = within(subscription.next_event()).await.unwrap();

        // Assert
        assert_eq!(
            event,
            Some(SubscriptionEvent::Reset {
                group_id,
                code: DataStreamResetCode::Cancelled
            })
        );
    }

    #[tokio::test]
    async fn a_fetch_returns_the_objects_of_the_group_then_ends() {
        // Arrange
        let (client, server) = connected_client_sessions("client-fetch").await;
        let writer = server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        for (new_group, payload) in [(true, b"o0"), (false, b"o1")] {
            writer
                .write(
                    Bytes::from_static(payload),
                    new_group,
                    ExtensionHeaders::default(),
                )
                .await
                .unwrap();
        }
        let largest = within(client.track_status(NAMESPACE, "chat"))
            .await
            .unwrap()
            .unwrap();

        // Act
        let fetch = within(client.fetch(
            NAMESPACE,
            "chat",
            Location {
                group_id: largest.group_id,
                object_id: 0,
            },
            Location {
                group_id: largest.group_id,
                object_id: 0,
            },
        ))
        .await
        .unwrap();
        let mut payloads = Vec::new();
        while let Some(object) = within(fetch.next()).await.unwrap() {
            payloads.push(object.payload);
        }

        // Assert
        assert_eq!(largest.object_id, 1);
        assert_eq!(
            payloads,
            [Bytes::from_static(b"o0"), Bytes::from_static(b"o1")]
        );
    }

    #[tokio::test]
    async fn a_fetch_the_peer_rejects_fails_with_its_request_error() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-fetch-rejected").await;
        let location = Location {
            group_id: 0,
            object_id: 0,
        };

        // Act
        let failed = within(client.fetch(NAMESPACE, "missing", location, location)).await;

        // Assert
        let Err(FetchError::Request(rejected)) = failed else {
            panic!("expected the FETCH to be rejected");
        };
        assert_eq!(rejected.kind, RequestKind::Fetch);
        assert_ne!(rejected.code(), RequestErrorCode::InternalError);
    }

    #[tokio::test]
    async fn track_status_of_a_track_without_objects_is_none() {
        // Arrange
        let (client, server) = connected_client_sessions("client-track-status").await;
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();

        // Act
        let largest = within(client.track_status(NAMESPACE, "chat")).await;

        // Assert
        assert_eq!(largest.unwrap(), None);
    }

    #[tokio::test]
    async fn a_rejected_request_carries_the_draft_error_code() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-request-error").await;

        // Act
        let rejected = within(client.subscribe(NAMESPACE, "missing", SubscribeOptions::default()))
            .await
            .err()
            .unwrap();

        // Assert
        assert_eq!(rejected.kind, RequestKind::Subscribe);
        assert_eq!(rejected.code(), RequestErrorCode::TrackDoesNotExist);
        assert_eq!(rejected.reason(), "missing is not published here");
    }

    #[tokio::test]
    async fn a_redirected_request_carries_the_peer_s_redirect() {
        // Arrange
        let (client, server) =
            connected_sessions("client-request-redirect", Version::Draft18).await;
        let client = Session::new(client);
        let target = Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["room", "bob"]),
            track_name: TrackName::from("chat"),
        };

        // Act
        let (subscribed, ()) = tokio::join!(
            within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default())),
            async {
                let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE from the client");
                };
                handler
                    .redirect(target.clone(), "moved".to_string())
                    .await
                    .unwrap();
            }
        );
        let rejected = subscribed.err().unwrap();

        // Assert: draft-18 §10.6.1
        assert_eq!(rejected.code(), RequestErrorCode::Redirect);
        assert_eq!(rejected.redirect(), Some(&target));
    }

    #[tokio::test]
    async fn refreshing_the_token_of_a_session_connected_without_one_fails() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-refresh-tokenless").await;
        let read_claims = TokenClaimsReader::new(|_| {
            Some(TokenClaims {
                app_id: "app".to_string(),
                expires_at: None,
            })
        });

        // Act
        let refreshed = within(client.refresh_token("renewed".to_string(), read_claims)).await;

        // Assert
        assert!(refreshed.is_err());
    }

    #[tokio::test]
    async fn a_watch_reports_a_namespace_announced_and_withdrawn_under_its_prefix() {
        // Arrange
        let (client, server) = connected_client_sessions("client-watch").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        let announcement = within(server.announce(NAMESPACE)).await.unwrap();
        let published = within(watch.next()).await;
        within(announcement.close()).await.unwrap();
        let withdrawn = within(watch.next()).await;

        // Assert
        let namespace = TrackNamespace::from(NAMESPACE);
        assert_eq!(
            [published, withdrawn],
            [
                Some(NamespaceEvent {
                    namespace: namespace.clone(),
                    active: true,
                }),
                Some(NamespaceEvent {
                    namespace,
                    active: false,
                }),
            ]
        );
    }

    #[tokio::test]
    async fn a_namespace_field_containing_a_slash_stays_one_field() {
        // Arrange
        let (client, server) = connected_client_sessions("client-watch-slash").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let namespace = ["room", "directory/filename"];

        // Act
        within(server.announce(&namespace)).await.unwrap();
        let published = within(watch.next()).await;

        // Assert
        assert_eq!(
            published,
            Some(NamespaceEvent {
                namespace: TrackNamespace::from(namespace),
                active: true,
            })
        );
    }

    #[tokio::test]
    async fn closing_a_namespace_watch_ends_the_read_that_waits() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-watch-close").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        let (event, closed) = within(async { tokio::join!(watch.next(), watch.close()) }).await;

        // Assert
        closed.unwrap();
        assert_eq!(event, None);
        assert_eq!(watch.next().await, None);
    }

    #[tokio::test]
    async fn closing_with_an_error_ends_the_namespace_watches() {
        // Arrange
        let (client, server) = connected_client_sessions("client-close-with-error").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        client.close_with_error(TerminationErrorCode::NoError, "closed by the application");
        let close = within(server.closed()).await;

        // Assert
        assert_eq!(close.code, Some(0));
        assert_eq!(close.reason, "closed by the application");
        assert_eq!(within(watch.next()).await, None);
    }

    #[tokio::test]
    async fn closing_the_session_ends_its_namespace_watches() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-close").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        within(client.close()).await;

        // Assert
        assert_eq!(within(watch.next()).await, None);
    }

    #[tokio::test]
    async fn the_peer_closing_the_session_ends_its_namespace_watches() {
        // Arrange
        let (client, server) = connected_client_sessions("client-peer-close").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        within(server.close()).await;

        // Assert
        assert_eq!(within(watch.next()).await, None);
    }

    #[tokio::test]
    async fn dropping_the_session_ends_subscriber_namespace_and_demand_waits() {
        // Arrange
        let (client, server) = connected_client_sessions("client-drop-session").await;
        let writer = client
            .publish_track(&["ns"], "t", Default::default())
            .await
            .unwrap();
        let on_demand = client
            .publish_track(&["ns"], "demand", ON_DEMAND)
            .await
            .unwrap();
        assert!(!within(on_demand.demand_change()).await.unwrap());
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act: abort the route loop, then let the peer disconnect
        drop(client);
        drop(server);
        let (subscribed, demand, event) = within(async {
            tokio::join!(
                writer.next_subscriber(),
                on_demand.demand_change(),
                watch.next(),
            )
        })
        .await;

        // Assert
        assert!(!subscribed);
        assert!(demand.is_err(), "{demand:?}");
        assert_eq!(event, None);
    }

    #[tokio::test]
    async fn a_track_published_after_close_ends_next_subscriber_and_demand() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-publish-after-close").await;
        within(client.close()).await;

        // Act
        let writer = client
            .publish_track(&["ns"], "t", Default::default())
            .await
            .unwrap();
        let on_demand = client
            .publish_track(&["ns"], "demand", ON_DEMAND)
            .await
            .unwrap();
        let (subscribed, demand) =
            within(async { tokio::join!(writer.next_subscriber(), on_demand.demand_change()) })
                .await;

        // Assert
        assert!(!subscribed);
        assert!(demand.is_err(), "{demand:?}");
    }

    #[tokio::test]
    async fn a_namespace_watch_opened_after_the_routes_end_ends() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-watch-during-close").await;

        // Act: `close` ends the routes, then waits for acknowledgements before the transport closes
        client.event_loop.stop();
        client.routes.end();
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Assert
        assert_eq!(within(watch.next()).await, None);
    }

    #[tokio::test]
    async fn a_track_watch_opened_after_the_routes_end_ends() {
        // Arrange
        let (client, _server) = connected_client_sessions("client-track-watch-during-close").await;

        // Act: `close` ends the routes, then waits for acknowledgements before the transport closes
        client.event_loop.stop();
        client.routes.end();
        let watch = within(client.watch_tracks(&["room"])).await.unwrap();

        // Assert
        assert!(within(watch.next()).await.is_none());
    }

    #[tokio::test]
    async fn unannounce_withdraws_a_namespace_announces_reported() {
        // Arrange
        let (client, server) = connected_client_sessions("client-unannounce").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        within(server.announce(NAMESPACE)).await.unwrap();
        within(watch.next()).await;
        let announced = server.announces(NAMESPACE);

        // Act
        within(server.unannounce(NAMESPACE)).await.unwrap();
        let withdrawn = within(watch.next()).await;

        // Assert
        assert!(announced);
        assert!(!server.announces(NAMESPACE));
        assert_eq!(withdrawn.map(|event| event.active), Some(false));
    }

    #[tokio::test]
    async fn closed_resolves_without_borrowing_the_session() {
        // Arrange
        let (client, server) = connected_client_sessions("client-closed-owned").await;
        let closed = tokio::spawn(client.closed());

        // Act
        within(server.close()).await;

        // Assert
        assert_eq!(within(closed).await.unwrap().code, Some(0));
        assert_eq!(client.url_scheme(), "moqt");
    }

    struct RecordRequests(mpsc::UnboundedSender<String>);

    #[async_trait]
    impl EventHandler for RecordRequests {
        async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
            let request = match &event {
                SessionEvent::SubscribeNameSpace(handler) => {
                    format!("SUBSCRIBE_NAMESPACE {}", handler.track_namespace_prefix)
                }
                SessionEvent::Unsubscribe(_) => "UNSUBSCRIBE".to_string(),
                SessionEvent::UnsubscribeNamespace(handler) => {
                    format!("UNSUBSCRIBE_NAMESPACE {}", handler.track_namespace_prefix)
                }
                _ => return Some(event),
            };
            let _ = self.0.send(request);
            Some(event)
        }
    }

    fn record_requests(session: &Session) -> mpsc::UnboundedReceiver<String> {
        let (sender, receiver) = mpsc::unbounded_channel();
        session.add_handler(Arc::new(RecordRequests(sender)));
        receiver
    }

    const QUIET: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn dropping_a_subscription_unsubscribes() {
        // Arrange
        let (client, server) = connected_client_sessions("client-drop-subscription").await;
        let mut requests = record_requests(&server);
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();

        // Act
        drop(subscription);
        let unsubscribe = within(requests.recv()).await;

        // Assert
        assert_eq!(unsubscribe.as_deref(), Some("UNSUBSCRIBE"));
    }

    #[tokio::test]
    async fn dropping_a_closed_or_ended_subscription_sends_nothing() {
        // Arrange
        let (client, server) = connected_client_sessions("client-drop-ended-subscription").await;
        let mut requests = record_requests(&server);
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let ending = server
            .publish_track(NAMESPACE, "audio_ja", PublishTrackOptions::default())
            .await
            .unwrap();
        let closed = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let ended = within(client.subscribe(NAMESPACE, "audio_ja", SubscribeOptions::default()))
            .await
            .unwrap();
        within(closed.close()).await.unwrap();
        let closing = within(requests.recv()).await;
        within(ending.end()).await.unwrap();
        let done = within(ended.done()).await;

        // Act
        drop(closed);
        drop(ended);
        let more = tokio::time::timeout(QUIET, requests.recv()).await;

        // Assert
        assert_eq!(closing.as_deref(), Some("UNSUBSCRIBE"));
        assert_eq!(
            done.map(|done| done.code),
            Some(PublishDoneCode::TrackEnded)
        );
        assert!(more.is_err(), "{more:?}");
    }

    #[tokio::test]
    async fn dropping_a_namespace_watch_unsubscribes() {
        // Arrange
        let (client, server) = connected_client_sessions("client-drop-watch").await;
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let mut requests = record_requests(&server);

        // Act
        drop(watch);
        let unsubscribe = within(requests.recv()).await;

        // Assert
        assert_eq!(unsubscribe.as_deref(), Some("UNSUBSCRIBE_NAMESPACE room"));
    }

    #[tokio::test]
    async fn dropping_a_closed_namespace_watch_sends_nothing() {
        // Arrange: draft-14 names only the prefix in UNSUBSCRIBE_NAMESPACE, so a second one would reach the peer
        let (client, server) =
            connected_sessions("client-drop-closed-watch", Version::Draft14).await;
        let (client, server) = (Session::new(client), Session::new(server));
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let mut requests = record_requests(&server);
        within(watch.close()).await.unwrap();
        let closing = within(requests.recv()).await;

        // Act
        drop(watch);
        let more = tokio::time::timeout(QUIET, requests.recv()).await;

        // Assert
        assert_eq!(closing.as_deref(), Some("UNSUBSCRIBE_NAMESPACE room"));
        assert!(more.is_err(), "{more:?}");
    }

    #[tokio::test]
    async fn watching_a_prefix_right_after_dropping_its_watch_unsubscribes_first() {
        // Arrange: draft-14 names only the prefix in UNSUBSCRIBE_NAMESPACE, so one sent after the new SUBSCRIBE_NAMESPACE would end the new watch at the peer
        let (client, server) = connected_sessions("client-drop-rewatch", Version::Draft14).await;
        let (client, server) = (Session::new(client), Session::new(server));
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let mut requests = record_requests(&server);

        // Act
        drop(watch);
        let _watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let first = within(requests.recv()).await;
        let second = within(requests.recv()).await;

        // Assert
        assert_eq!(
            [first.as_deref(), second.as_deref()],
            [
                Some("UNSUBSCRIBE_NAMESPACE room"),
                Some("SUBSCRIBE_NAMESPACE room")
            ]
        );
    }

    #[tokio::test]
    async fn watching_tracks_under_a_prefix_right_after_dropping_its_watch_unsubscribes_first() {
        // Arrange
        let (client, server) =
            connected_sessions("client-watch-tracks-rewatch", Version::Draft14).await;
        let (client, server) = (Session::new(client), Session::new(server));
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let mut requests = record_requests(&server);

        // Act
        drop(watch);
        let _watch = within(client.watch_tracks(&["room"])).await.unwrap();
        let first = within(requests.recv()).await;
        let second = within(requests.recv()).await;

        // Assert
        assert_eq!(
            [first.as_deref(), second.as_deref()],
            [
                Some("UNSUBSCRIBE_NAMESPACE room"),
                Some("SUBSCRIBE_NAMESPACE room")
            ]
        );
    }

    #[tokio::test]
    async fn following_a_track_right_after_dropping_its_watch_unsubscribes_first() {
        // Arrange
        let (client, server) =
            connected_sessions("client-follow-track-rewatch", Version::Draft14).await;
        let (client, server) = (Session::new(client), Session::new(server));
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();
        let mut requests = record_requests(&server);

        // Act
        drop(watch);
        let _follower = within(client.follow_track(&["room"], "track"))
            .await
            .unwrap();
        let first = within(requests.recv()).await;
        let second = within(requests.recv()).await;

        // Assert
        assert_eq!(
            [first.as_deref(), second.as_deref()],
            [
                Some("UNSUBSCRIBE_NAMESPACE room"),
                Some("SUBSCRIBE_NAMESPACE room")
            ]
        );
    }

    #[tokio::test]
    async fn dropping_a_subscription_and_a_watch_outside_a_runtime_does_not_panic() {
        // Arrange
        let (client, server) = connected_client_sessions("client-drop-outside-runtime").await;
        server
            .publish_track(NAMESPACE, "chat", PublishTrackOptions::default())
            .await
            .unwrap();
        let subscription = within(client.subscribe(NAMESPACE, "chat", SubscribeOptions::default()))
            .await
            .unwrap();
        let watch = within(client.watch_namespaces(&["room"])).await.unwrap();

        // Act
        let dropped = std::thread::spawn(move || drop((subscription, watch))).join();

        // Assert
        assert!(dropped.is_ok());
    }
}
