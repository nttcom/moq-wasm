use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use moqt::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, RequestErrorCode, Session,
    SessionEvent, Subscription, TrackEvent, TrackName, TrackNamespace, TrackObject, TrackReader,
    Version, client,
    object::{DataReceiver, Subgroup, SubgroupStart, TrackData},
    server::ServerConfig,
    subscribe::{FilterType, SubscribeOption},
};
use msf::{CATALOG_TRACK_NAME, Catalog};
use tokio::sync::{mpsc, oneshot, watch};

use super::{TEST_TIMEOUT, self_signed_server_config, utf8_name, utf8_path};
use crate::{
    broadcast::{Broadcast, VIDEO_TRACK_NAME},
    namespace_path::parse_namespace_path,
};

/// Holds the accept of the publisher's connection.
struct AcceptGate {
    dialed: oneshot::Sender<()>,
    accept: oneshot::Receiver<()>,
}

enum FirstPublish {
    Held(oneshot::Receiver<()>),
    Refused,
}

/// What the relay holds back or refuses.
#[derive(Default)]
struct Gates {
    namespace: Option<oneshot::Receiver<()>>,
    catalog: Option<oneshot::Receiver<()>>,
    first_publish: Option<(&'static str, FirstPublish)>,
    accept: Option<AcceptGate>,
}

pub(crate) struct FakeRelay {
    pub(crate) url: String,
    pub(crate) session: oneshot::Receiver<Arc<Session>>,
    connected_session: Option<Arc<Session>>,
    pub(crate) requests: mpsc::UnboundedReceiver<String>,
    pub(crate) published: mpsc::UnboundedReceiver<Subscription>,
    pub(crate) video_objects: mpsc::UnboundedReceiver<TrackObject>,
    pub(crate) catalog_objects: mpsc::UnboundedReceiver<TrackObject>,
    /// The namespaces whose catalog track was published.
    catalog_namespaces: Arc<Mutex<Vec<TrackNamespace>>>,
    newest_read_catalog_group: Option<u64>,
    track_data: mpsc::UnboundedReceiver<(String, DataReceiver)>,
}

impl FakeRelay {
    pub(crate) fn spawn(name: &str) -> Self {
        Self::spawn_gated(name, None, None)
    }

    pub(crate) fn spawn_draft18(name: &str) -> Self {
        Self::spawn_with(name, Version::Draft18, Gates::default())
    }

    /// Holds the first PUBLISH of `track_name` until `publish_gate`. `*`
    /// answers no PUBLISH at all.
    pub(crate) fn spawn_holding_publish(
        name: &str,
        version: Version,
        track_name: &'static str,
        publish_gate: oneshot::Receiver<()>,
    ) -> Self {
        Self::spawn_with(
            name,
            version,
            Gates {
                first_publish: Some((track_name, FirstPublish::Held(publish_gate))),
                ..Gates::default()
            },
        )
    }

    pub(crate) fn spawn_refusing_publish(name: &str, track_name: &'static str) -> Self {
        Self::spawn_with(
            name,
            Version::Draft14,
            Gates {
                first_publish: Some((track_name, FirstPublish::Refused)),
                ..Gates::default()
            },
        )
    }

    /// `namespace_gate` holds the answer to every PUBLISH_NAMESPACE until it
    /// opens.
    pub(crate) fn spawn_gated(
        name: &str,
        namespace_gate: Option<oneshot::Receiver<()>>,
        catalog_gate: Option<oneshot::Receiver<()>>,
    ) -> Self {
        Self::spawn_with(
            name,
            Version::Draft14,
            Gates {
                namespace: namespace_gate,
                catalog: catalog_gate,
                ..Gates::default()
            },
        )
    }

    /// Leaves the publisher's connection waiting: the first receiver resolves
    /// once it dialed, and it is accepted on a send through the sender.
    pub(crate) fn spawn_holding_accept(
        name: &str,
    ) -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (dialed_sender, dialed) = oneshot::channel();
        let (accept, accept_receiver) = oneshot::channel();
        let gate = AcceptGate {
            dialed: dialed_sender,
            accept: accept_receiver,
        };
        let gates = Gates {
            accept: Some(gate),
            ..Gates::default()
        };
        let relay = Self::spawn_with(name, Version::Draft14, gates);
        (relay, dialed, accept)
    }

    fn spawn_with(name: &str, version: Version, gates: Gates) -> Self {
        let Gates {
            namespace: namespace_gate,
            catalog: catalog_gate,
            first_publish,
            accept: accept_gate,
        } = gates;
        let config = ServerConfig {
            versions: vec![version],
            ..self_signed_server_config(name)
        };
        let endpoint = Endpoint::<NATIVE>::create_server(&config).unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let (session_sender, session) = oneshot::channel();
        let (request_sender, requests) = mpsc::unbounded_channel();
        let (published_sender, published) = mpsc::unbounded_channel();
        let (video_object_sender, video_objects) = mpsc::unbounded_channel();
        let (catalog_object_sender, catalog_objects) = mpsc::unbounded_channel();
        let (track_data_sender, track_data) = mpsc::unbounded_channel();
        let catalog_namespaces = Arc::new(Mutex::new(Vec::new()));
        let seen_catalog_namespaces = catalog_namespaces.clone();
        let namespace_gate = namespace_gate.map(|gate| {
            let (open, opened) = watch::channel(false);
            tokio::spawn(async move {
                let _ = gate.await;
                open.send_replace(true);
            });
            opened
        });
        tokio::spawn(async move {
            let (mut catalog_gate, mut first_publish) = (catalog_gate, first_publish);
            let mut published_tracks = HashMap::new();
            let mut unanswered = Vec::new();
            let incoming = endpoint.accept().await.unwrap();
            if let Some(gate) = accept_gate {
                let _ = gate.dialed.send(());
                let _ = gate.accept.await;
            }
            let handshake = incoming.await.unwrap();
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            let _ = session_sender.send(session.clone());
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH_NAMESPACE {}",
                            utf8_path(&handler.track_namespace)
                        ));
                        let gate = namespace_gate.clone();
                        tokio::spawn(async move {
                            if let Some(mut gate) = gate {
                                let _ = gate.wait_for(|open| *open).await;
                            }
                            handler.ok().await.unwrap();
                        });
                    }
                    SessionEvent::Publish(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH {}/{}",
                            utf8_path(&handler.track_namespace),
                            utf8_name(&handler.track_name)
                        ));
                        if matches!(first_publish, Some(("*", _))) {
                            unanswered.push(handler);
                            continue;
                        }
                        if let Some((track_name, _)) = &first_publish
                            && handler.track_name == *track_name
                            && let Some((_, first)) = first_publish.take()
                        {
                            match first {
                                FirstPublish::Held(gate) => {
                                    published_tracks.insert(
                                        handler.request_id,
                                        format!(
                                            "{}/{}",
                                            utf8_path(&handler.track_namespace),
                                            utf8_name(&handler.track_name)
                                        ),
                                    );
                                    tokio::spawn(async move {
                                        let _ = gate.await;
                                        let _ = handler
                                            .ok(0, FilterType::LargestObject, handler.forward)
                                            .await;
                                    });
                                }
                                FirstPublish::Refused => {
                                    let _ = handler
                                        .error(RequestErrorCode::InternalError, String::new())
                                        .await;
                                }
                            }
                            continue;
                        }
                        if handler.track_name == CATALOG_TRACK_NAME {
                            let mut seen = seen_catalog_namespaces.lock().unwrap();
                            if !seen.contains(&handler.track_namespace) {
                                seen.push(handler.track_namespace.clone());
                            }
                        }
                        let object_sender = match utf8_name(&handler.track_name) {
                            VIDEO_TRACK_NAME => Some(video_object_sender.clone()),
                            CATALOG_TRACK_NAME => Some(catalog_object_sender.clone()),
                            _ => None,
                        };
                        handler.accept_data_receiver().await;
                        let subscription = handler
                            .ok(0, FilterType::LargestObject, handler.forward)
                            .await
                            .unwrap();
                        published_tracks.insert(
                            subscription.request_id(),
                            format!(
                                "{}/{}",
                                utf8_path(&handler.track_namespace),
                                utf8_name(&handler.track_name)
                            ),
                        );
                        if let Some(sender) = object_sender {
                            let session = session.clone();
                            let subscription = subscription.clone();
                            let gate = (handler.track_name == CATALOG_TRACK_NAME)
                                .then(|| catalog_gate.take())
                                .flatten();
                            tokio::spawn(async move {
                                if let Some(gate) = gate {
                                    let _ = gate.await;
                                }
                                let Ok(receiver) = session
                                    .subscriber()
                                    .accept_data_receiver(&subscription)
                                    .await
                                else {
                                    return;
                                };
                                let mut reader = TrackReader::new(receiver);
                                while let Ok(Some(object)) = reader.next_object().await {
                                    let _ = sender.send(object);
                                }
                            });
                        } else if let Ok(receiver) = session
                            .subscriber()
                            .accept_data_receiver(&subscription)
                            .await
                        {
                            let _ = track_data_sender
                                .send((utf8_name(&handler.track_name).to_string(), receiver));
                        }
                        let _ = published_sender.send(subscription);
                    }
                    SessionEvent::PublishNamespaceDone(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH_NAMESPACE_DONE {}",
                            utf8_path(&handler.track_namespace)
                        ));
                    }
                    SessionEvent::PublishDone(handler) => {
                        if let Some(track) = published_tracks.get(&handler.request_id()) {
                            let _ = request_sender.send(format!("PUBLISH_DONE {track}"));
                        }
                    }
                    SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => break,
                    _ => {}
                }
            }
        });
        Self {
            url,
            session,
            connected_session: None,
            requests,
            published,
            video_objects,
            catalog_objects,
            catalog_namespaces,
            newest_read_catalog_group: None,
            track_data,
        }
    }

    pub(crate) async fn connect(&self) -> Arc<client::Session> {
        let config = ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            ..ClientConfig::default()
        };
        Arc::new(client::Session::connect(&self.url, &config).await.unwrap())
    }

    pub(crate) async fn broadcast(&self, namespace: &[&str]) -> Broadcast {
        let namespace = namespace.iter().map(ToString::to_string).collect();
        Broadcast::new(&self.connect().await, namespace)
    }

    pub(crate) async fn subscribe(&mut self, namespace: &str, track_name: &str) -> Subscription {
        let session = self.session().await;
        tokio::time::timeout(
            TEST_TIMEOUT,
            session.subscriber().subscribe(
                parse_namespace_path(namespace),
                TrackName::from(track_name),
                SubscribeOption::default(),
            ),
        )
        .await
        .expect("the SUBSCRIBE must be answered")
        .unwrap()
    }

    pub(crate) async fn first_object(&mut self, subscription: &Subscription) -> TrackObject {
        self.subscribed_objects(subscription, 1)
            .await
            .pop()
            .expect("the track must not end before its first object")
    }

    /// Fewer than `count` when the track ends first.
    pub(crate) async fn subscribed_objects(
        &mut self,
        subscription: &Subscription,
        count: usize,
    ) -> Vec<TrackObject> {
        let session = self.session().await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = session
                .subscriber()
                .accept_data_receiver(subscription)
                .await
                .unwrap();
            read_objects(receiver, count).await
        })
        .await
        .expect("the objects of the subscription must arrive")
    }

    pub(crate) async fn track_events(&mut self, track_name: &str, count: usize) -> Vec<TrackEvent> {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = self.track_receiver(track_name).await;
            let mut reader = TrackReader::new(receiver);
            let mut events = Vec::new();
            while events.len() < count {
                match reader.next_event().await.unwrap() {
                    Some(event) => events.push(event),
                    None => break,
                }
            }
            events
        })
        .await
        .expect("the events of the track must arrive")
    }

    pub(crate) async fn unsubscribe_published(&mut self, session: &Session) {
        while let Ok(subscription) = self.published.try_recv() {
            session
                .subscriber()
                .unsubscribe(&subscription)
                .await
                .unwrap();
        }
    }

    pub(crate) async fn wait_for_video_group(&mut self, group_id: u64) {
        let mut seen = Vec::new();
        let arrived = tokio::time::timeout(TEST_TIMEOUT, async {
            while let Some(object) = self.video_objects.recv().await {
                seen.push(object.group_id);
                if object.group_id == group_id {
                    return;
                }
            }
        })
        .await;
        assert!(
            arrived.is_ok(),
            "video group {group_id} must arrive at {}, saw {seen:?}",
            self.url
        );
    }

    pub(crate) async fn session(&mut self) -> Arc<Session> {
        if let Some(session) = &self.connected_session {
            return session.clone();
        }
        let session = tokio::time::timeout(TEST_TIMEOUT, &mut self.session)
            .await
            .expect("the publisher must connect")
            .unwrap();
        self.connected_session = Some(session.clone());
        session
    }

    pub(crate) async fn wait_for_request(&mut self, expected: &str) -> Vec<String> {
        let mut seen = Vec::new();
        let arrived = tokio::time::timeout(TEST_TIMEOUT, async {
            while let Some(request) = self.requests.recv().await {
                let found = request == expected;
                seen.push(request);
                if found {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(arrived, Ok(true), "{expected} must arrive, saw {seen:?}");
        seen
    }

    pub(crate) async fn wait_for_publish_done(
        &mut self,
        namespace: &str,
        tracks: &[&str],
    ) -> Vec<String> {
        let mut pending: BTreeSet<String> = tracks
            .iter()
            .map(|track| format!("PUBLISH_DONE {namespace}/{track}"))
            .collect();
        let mut seen = Vec::new();
        let _ = tokio::time::timeout(TEST_TIMEOUT, async {
            while !pending.is_empty()
                && let Some(request) = self.requests.recv().await
            {
                pending.remove(&request);
                seen.push(request);
            }
        })
        .await;
        assert!(
            pending.is_empty(),
            "PUBLISH_DONE must arrive for {pending:?}, saw {seen:?}"
        );
        seen
    }

    /// The catalogs not read yet, once every catalog sent so far arrived: the publisher's
    /// TRACK_STATUS names the newest one. A background task may not have sent its catalog yet;
    /// wait for that one with `catalog_where`.
    pub(crate) async fn received_catalogs(&mut self) -> Vec<TrackObject> {
        let mut catalogs = Vec::new();
        if self.newest_read_catalog_group.is_none() {
            catalogs.push(self.next_catalog().await);
        }
        let newest_sent = self.newest_sent_catalog_group().await;
        while self.newest_read_catalog_group < Some(newest_sent) {
            catalogs.push(self.next_catalog().await);
        }
        catalogs
    }

    pub(crate) async fn newest_catalog(&mut self) -> Catalog {
        let catalogs = self.received_catalogs().await;
        let newest = catalogs
            .iter()
            .max_by_key(|object| object.group_id)
            .expect("a catalog must arrive");
        serde_json::from_slice(&newest.payload).unwrap()
    }

    pub(crate) async fn catalog_where(&mut self, expected: impl Fn(&Catalog) -> bool) -> Catalog {
        loop {
            let object = self.next_catalog().await;
            let catalog = serde_json::from_slice(&object.payload).unwrap();
            if expected(&catalog) {
                return catalog;
            }
        }
    }

    async fn next_catalog(&mut self) -> TrackObject {
        let object = tokio::time::timeout(TEST_TIMEOUT, self.catalog_objects.recv())
            .await
            .expect("a catalog must arrive")
            .expect("the relay keeps reading the catalog");
        self.newest_read_catalog_group = self.newest_read_catalog_group.max(Some(object.group_id));
        object
    }

    async fn newest_sent_catalog_group(&mut self) -> u64 {
        let namespaces = self.catalog_namespaces.lock().unwrap().clone();
        let [namespace] = namespaces.as_slice() else {
            panic!("catalogs are read from a relay of one namespace, saw {namespaces:?}");
        };
        let subscriber = self.session().await.subscriber();
        let status = tokio::time::timeout(
            TEST_TIMEOUT,
            subscriber.track_status(
                namespace.clone(),
                TrackName::from(CATALOG_TRACK_NAME),
                Vec::new(),
            ),
        )
        .await
        .expect("the TRACK_STATUS must be answered")
        .expect("the publisher has the catalog track");
        status
            .content_exists
            .largest()
            .expect("the publisher sent a catalog")
            .group_id
    }

    pub(crate) async fn track_reader(&mut self, track_name: &str) -> TrackReader {
        let receiver = tokio::time::timeout(TEST_TIMEOUT, self.track_receiver(track_name))
            .await
            .expect("the track must be published");
        TrackReader::new(receiver)
    }

    async fn track_receiver(&mut self, track_name: &str) -> DataReceiver {
        loop {
            let (name, receiver) = self.track_data.recv().await.unwrap();
            if name == track_name {
                return receiver;
            }
        }
    }

    pub(crate) async fn first_track_object(&mut self, track_name: &str) -> TrackObject {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = self.track_receiver(track_name).await;
            TrackReader::new(receiver)
                .next_object()
                .await
                .unwrap()
                .expect("the track must not end before its first object")
        })
        .await
        .expect("an object of the track must arrive")
    }

    pub(crate) async fn track_objects(
        &mut self,
        track_name: &str,
        count: usize,
    ) -> Vec<TrackObject> {
        tokio::time::timeout(TEST_TIMEOUT, async {
            read_objects(self.track_receiver(track_name).await, count).await
        })
        .await
        .expect("the objects of the track must arrive")
    }

    pub(crate) async fn first_subgroup_header(&mut self, track_name: &str) -> SubgroupStart {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut receiver = self.track_receiver(track_name).await;
            let Some(TrackData::Subgroup(mut stream)) = receiver.next().await.unwrap() else {
                panic!("{track_name} must be sent on subgroup streams");
            };
            let Some(Subgroup::Header(header)) = stream.receive().await.unwrap() else {
                panic!("a subgroup stream must begin with its header");
            };
            header
        })
        .await
        .expect("a subgroup of the track must arrive")
    }

    pub(crate) fn received_requests(&mut self) -> Vec<String> {
        let mut requests = Vec::new();
        while let Ok(request) = self.requests.try_recv() {
            requests.push(request);
        }
        requests
    }
}

async fn read_objects(receiver: DataReceiver, count: usize) -> Vec<TrackObject> {
    let mut reader = TrackReader::new(receiver);
    let mut objects = Vec::new();
    while objects.len() < count {
        match reader.next_object().await.unwrap() {
            Some(object) => objects.push(object),
            None => break,
        }
    }
    objects
}
