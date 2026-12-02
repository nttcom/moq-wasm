use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use moqt::{
    AuthorizationToken, Endpoint, NATIVE, Session, SessionEvent, Subscription, TrackObject,
    TrackProperties, TrackReader, Version,
    object::{ContentExists, DataReceiver, Subgroup, SubgroupStart, TrackData},
    server::ServerConfig,
    subscribe::{FilterType, SubscribeOption},
};
use msf::{CATALOG_TRACK_NAME, Catalog};
use tokio::sync::{mpsc, oneshot};

use super::{TEST_TIMEOUT, self_signed_server_config};
use crate::{
    broadcast::VIDEO_TRACK_NAME,
    relay_connection::{MoqtTarget, RelayConnection},
};

/// A JWT of the app `app`; `name`, its signature segment, tells tokens apart.
pub(crate) fn token(name: &str) -> String {
    jwt(r#"{"appId":"app"}"#, name)
}

/// `token` that expires at `exp`, in Unix seconds.
pub(crate) fn expiring_token(name: &str, exp: u64) -> String {
    jwt(&format!(r#"{{"appId":"app","exp":{exp}}}"#), name)
}

fn jwt(payload: &str, name: &str) -> String {
    format!("e30.{}.{name}", URL_SAFE_NO_PAD.encode(payload))
}

/// A relay that accepts one publisher session and answers its
/// PUBLISH_NAMESPACE, PUBLISH, and token refreshes (TRACK_STATUS).
pub(crate) struct FakeRelay {
    pub(crate) url: String,
    pub(crate) session: oneshot::Receiver<Arc<Session>>,
    connected_session: Option<Arc<Session>>,
    /// The AUTHORIZATION TOKEN parameters of the publisher's CLIENT_SETUP.
    pub(crate) authorization_tokens: oneshot::Receiver<Vec<AuthorizationToken>>,
    pub(crate) requests: mpsc::UnboundedReceiver<String>,
    pub(crate) published: mpsc::UnboundedReceiver<Subscription>,
    pub(crate) video_objects: mpsc::UnboundedReceiver<TrackObject>,
    pub(crate) catalog_objects: mpsc::UnboundedReceiver<TrackObject>,
    /// The data of every other published track, by track name.
    track_data: mpsc::UnboundedReceiver<(String, DataReceiver)>,
}

impl FakeRelay {
    pub(crate) fn spawn(name: &str) -> Self {
        Self::spawn_gated(name, None, None)
    }

    pub(crate) fn spawn_draft18(name: &str) -> Self {
        Self::spawn_with(name, Version::Draft18, None, None, None)
    }

    /// Answers the first PUBLISH of `track_name` only once `publish_gate`
    /// fires.
    pub(crate) fn spawn_holding_publish(
        name: &str,
        version: Version,
        track_name: &'static str,
        publish_gate: oneshot::Receiver<()>,
    ) -> Self {
        Self::spawn_with(name, version, None, None, Some((track_name, publish_gate)))
    }

    /// PUBLISH_NAMESPACE is answered only once `namespace_gate` fires;
    /// the catalog track is read only once `catalog_gate` fires.
    pub(crate) fn spawn_gated(
        name: &str,
        namespace_gate: Option<oneshot::Receiver<()>>,
        catalog_gate: Option<oneshot::Receiver<()>>,
    ) -> Self {
        Self::spawn_with(name, Version::Draft14, namespace_gate, catalog_gate, None)
    }

    fn spawn_with(
        name: &str,
        version: Version,
        namespace_gate: Option<oneshot::Receiver<()>>,
        catalog_gate: Option<oneshot::Receiver<()>>,
        held_publish: Option<(&'static str, oneshot::Receiver<()>)>,
    ) -> Self {
        let config = ServerConfig {
            versions: vec![version],
            ..self_signed_server_config(name)
        };
        let endpoint = Endpoint::<NATIVE>::create_server(&config).unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let (session_sender, session) = oneshot::channel();
        let (authorization_tokens_sender, authorization_tokens) = oneshot::channel();
        let (request_sender, requests) = mpsc::unbounded_channel();
        let (published_sender, published) = mpsc::unbounded_channel();
        let (video_object_sender, video_objects) = mpsc::unbounded_channel();
        let (catalog_object_sender, catalog_objects) = mpsc::unbounded_channel();
        let (track_data_sender, track_data) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (mut namespace_gate, mut catalog_gate, mut held_publish) =
                (namespace_gate, catalog_gate, held_publish);
            let mut published_tracks = HashMap::new();
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let _ = authorization_tokens_sender.send(handshake.authorization_tokens().to_vec());
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            let _ = session_sender.send(session.clone());
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => {
                        let _ = request_sender
                            .send(format!("PUBLISH_NAMESPACE {}", handler.track_namespace));
                        // Answered aside, so requests sent meanwhile are still recorded
                        let gate = namespace_gate.take();
                        tokio::spawn(async move {
                            if let Some(gate) = gate {
                                let _ = gate.await;
                            }
                            handler.ok().await.unwrap();
                        });
                    }
                    SessionEvent::PublishNamespaceDone(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH_NAMESPACE_DONE {}",
                            handler.track_namespace
                        ));
                    }
                    SessionEvent::Publish(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH {}/{}",
                            handler.track_namespace, handler.track_name
                        ));
                        if let Some((track_name, _)) = &held_publish
                            && *track_name == handler.track_name
                            && let Some((_, gate)) = held_publish.take()
                        {
                            published_tracks.insert(
                                handler.request_id,
                                format!("{}/{}", handler.track_namespace, handler.track_name),
                            );
                            tokio::spawn(async move {
                                let _ = gate.await;
                                let _ = handler
                                    .ok(0, FilterType::LargestObject, handler.forward)
                                    .await;
                            });
                            continue;
                        }
                        let object_sender = match handler.track_name.as_str() {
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
                            format!("{}/{}", handler.track_namespace, handler.track_name),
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
                            let _ = track_data_sender.send((handler.track_name.clone(), receiver));
                        }
                        let _ = published_sender.send(subscription);
                    }
                    SessionEvent::PublishDone(handler) => {
                        if let Some(track) = published_tracks.get(&handler.request_id()) {
                            let _ = request_sender.send(format!("PUBLISH_DONE {track}"));
                        }
                    }
                    SessionEvent::TrackStatus(handler) => {
                        let token = handler
                            .authorization_tokens()
                            .iter()
                            .find_map(|token| match token {
                                AuthorizationToken::UseValue { token_value, .. } => {
                                    Some(String::from_utf8_lossy(token_value).into_owned())
                                }
                                _ => None,
                            })
                            .unwrap_or_default();
                        let name = token.rsplit('.').next().unwrap_or_default();
                        let _ = request_sender.send(format!(
                            "TRACK_STATUS {}/{} {name}",
                            handler.track_namespace(),
                            handler.track_name()
                        ));
                        handler
                            .ok(0, ContentExists::False, TrackProperties::default())
                            .await
                            .unwrap();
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
            authorization_tokens,
            requests,
            published,
            video_objects,
            catalog_objects,
            track_data,
        }
    }

    /// A connection that opens its session to this relay on first use.
    pub(crate) fn connection(&self) -> RelayConnection {
        RelayConnection::new(Some(MoqtTarget {
            url: self.url.clone(),
            auth_token: None,
            refresh_token: None,
            verify_certificate: false,
        }))
    }

    /// A SUBSCRIBE as a viewer behind the relay would send.
    pub(crate) async fn subscribe(&mut self, namespace: &str, track_name: &str) -> Subscription {
        let session = self.session().await;
        tokio::time::timeout(
            TEST_TIMEOUT,
            session.subscriber().subscribe(
                namespace.to_string(),
                track_name.to_string(),
                SubscribeOption::default(),
            ),
        )
        .await
        .expect("the SUBSCRIBE must be answered")
        .unwrap()
    }

    pub(crate) async fn first_object(&mut self, subscription: &Subscription) -> TrackObject {
        let session = self.session().await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = session
                .subscriber()
                .accept_data_receiver(subscription)
                .await
                .unwrap();
            TrackReader::new(receiver).next_object().await.unwrap()
        })
        .await
        .expect("an object must arrive")
        .expect("the track must not end before its first object")
    }

    /// Mimics a draining relay whose subscribers have left.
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

    /// Returns every request seen until `expected`, which comes last.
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

    /// Waits for PUBLISH_DONE of each of `tracks` in `namespace`, in any
    /// order, and returns every request seen meanwhile.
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

    pub(crate) async fn received_catalogs(&mut self) -> Vec<TrackObject> {
        let mut catalogs = Vec::new();
        while let Ok(Some(object)) =
            tokio::time::timeout(Duration::from_millis(300), self.catalog_objects.recv()).await
        {
            catalogs.push(object);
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

    /// The first `count` objects of the published track `track_name`.
    pub(crate) async fn track_objects(
        &mut self,
        track_name: &str,
        count: usize,
    ) -> Vec<TrackObject> {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut reader = TrackReader::new(self.track_receiver(track_name).await);
            let mut objects = Vec::new();
            while objects.len() < count {
                match reader.next_object().await.unwrap() {
                    Some(object) => objects.push(object),
                    None => break,
                }
            }
            objects
        })
        .await
        .expect("the objects of the track must arrive")
    }

    /// The header of the first subgroup of the published track `track_name`.
    pub(crate) async fn first_subgroup_header(&mut self, track_name: &str) -> SubgroupStart {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut receiver = self.track_receiver(track_name).await;
            let TrackData::Subgroup(mut stream) = receiver.next().await.unwrap() else {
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
