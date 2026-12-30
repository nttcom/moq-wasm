use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use broadcast::{Broadcast, NamespaceKeys};
use bytes::Bytes;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, NATIVE, SessionEvent, TrackReader,
    client::{
        self, EventHandler, GroupStartOptions, HandlerFuture, PublishTrackOptions, Subscription,
        TrackWriter, WatchEvent,
    },
    object::ExtensionHeaders,
    publish::GroupBoundary,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::FilterType,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Map;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};

use crate::{
    arbiter::ArbiterConfig,
    record::{Record, decode_object, encode_object},
    tracks::{TrackKind, write_record},
};

use super::{Command, Robot};
use crate::tracks::now_ms;

pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("timed out")
}

pub(super) struct TestRoom {
    pub(super) room: String,
    pub(super) peer: Arc<client::Session>,
    robot_session: Option<Arc<client::Session>>,
    robot_tracks: Mutex<RobotTracks>,
    _accept_task: JoinHandle<()>,
}

struct RobotTracks {
    receiver: mpsc::UnboundedReceiver<(String, Subscription)>,
    received: HashMap<String, Subscription>,
}

impl TestRoom {
    pub(super) async fn spawn(name: &str, room: &str) -> Self {
        let (robot_session, peer) = connected_sessions(name).await;
        let watch = within(peer.watch_tracks(&elements(&format!("{room}/robot"))))
            .await
            .unwrap();
        let (track_sender, receiver) = mpsc::unbounded_channel();
        let accept_task = tokio::spawn(async move {
            while let Some(event) = watch.next().await {
                let WatchEvent::Track(request) = event else {
                    continue;
                };
                let track = request.track().to_string();
                let subscription = request
                    .accept_current_group(GroupStartOptions::default())
                    .await
                    .unwrap();
                let _ = track_sender.send((track, subscription));
            }
        });
        Self {
            room: room.to_string(),
            peer,
            robot_session: Some(robot_session),
            robot_tracks: Mutex::new(RobotTracks {
                receiver,
                received: HashMap::new(),
            }),
            _accept_task: accept_task,
        }
    }

    pub(super) async fn robot_track(&self, kind: TrackKind) -> Subscription {
        let mut tracks = self.robot_tracks.lock().await;
        loop {
            if let Some(subscription) = tracks.received.remove(kind.name()) {
                return subscription;
            }
            let (track, subscription) = within(tracks.receiver.recv())
                .await
                .expect("the room's session ended");
            tracks.received.insert(track, subscription);
        }
    }
}

async fn connected_sessions(name: &str) -> (Arc<client::Session>, Arc<client::Session>) {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("robotics-test-{name}-{}", std::process::id()));
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
    let server = Endpoint::<NATIVE>::create_server(&ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: moqt::DEFAULT_VERSIONS.to_vec(),
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
    })
    .unwrap();
    let url = format!("moqt://127.0.0.1:{}", server.local_port().unwrap());
    let client = Endpoint::<NATIVE>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        ..ClientConfig::default()
    })
    .unwrap();
    let (robot, peer) = within(async {
        tokio::join!(
            async { client.connect(&url).await.unwrap().await.unwrap() },
            async {
                let handshake = server.accept().await.unwrap().await.unwrap();
                handshake.accept(&tracing::Span::current()).await.unwrap()
            }
        )
    })
    .await;
    (
        Arc::new(client::Session::new(robot)),
        Arc::new(client::Session::new(peer)),
    )
}

/// Writes `state` streams, which the peer must not read, until the peer's
/// unidirectional stream credit is used up and a write blocks.
pub(super) async fn exhaust_stream_credit(robot: &Robot) {
    // `moqt` grants 1,000 streams, some of them open already.
    const NEARLY_ALL: usize = 950;
    within(async {
        let blocked_after = Duration::from_millis(200);
        let mut written = 0;
        let write = || {
            write_record(
                &robot.broadcast,
                TrackKind::State,
                GroupBoundary::Next,
                Map::new(),
            )
        };
        loop {
            match tokio::time::timeout(blocked_after, write()).await {
                Ok(_) => written += 1,
                Err(_) if written >= NEARLY_ALL => return,
                // A slow machine, not used up credit.
                Err(_) => {}
            }
        }
    })
    .await
}

pub(super) fn elements(path: &str) -> Vec<String> {
    path.split('/').map(str::to_string).collect()
}

pub(super) fn broadcast_on(session: &Arc<client::Session>, namespace: &str) -> Broadcast {
    Broadcast::new(session, elements(namespace))
}

pub(super) struct TestRobot {
    pub(super) robot: Robot,
    pub(super) session: Arc<client::Session>,
}

impl TestRobot {
    pub(super) async fn run(room: &mut TestRoom, config: ArbiterConfig) -> Self {
        let session = room.robot_session.take().expect("one robot per room");
        let broadcast = broadcast_on(&session, &format!("{}/robot", room.room));
        Self::start(session, &broadcast, &room.room, config).await
    }

    pub(super) async fn run_with_keys(
        room: &mut TestRoom,
        config: ArbiterConfig,
        keys: NamespaceKeys,
    ) -> Self {
        let session = room.robot_session.take().expect("one robot per room");
        session.add_handler(Arc::new(AcceptCatalog {
            session: session.clone(),
        }));
        let broadcast =
            Broadcast::with_keys(&session, elements(&format!("{}/robot", room.room)), keys)
                .unwrap();
        Self::start(session, &broadcast, &room.room, config).await
    }

    async fn start(
        session: Arc<client::Session>,
        broadcast: &Broadcast,
        room: &str,
        config: ArbiterConfig,
    ) -> Self {
        let robot = within(Robot::run(
            session.clone(),
            broadcast,
            elements(room),
            config,
        ))
        .await
        .unwrap();
        Self { robot, session }
    }

    pub(super) async fn next_command(&mut self) -> Command {
        within(self.robot.next_command())
            .await
            .expect("the robot stopped")
    }
}

pub(super) struct TestDriver {
    peer: Arc<client::Session>,
    namespace: Vec<String>,
    announcement: client::Announcement,
    tracks: HashMap<TrackKind, TrackWriter>,
    action_seq: u64,
}

impl TestDriver {
    pub(super) async fn join(room: &TestRoom, namespace: &str) -> Self {
        let mut driver = Self::announce(room, namespace).await;
        driver.publish_tracks().await;
        driver
    }

    pub(super) async fn announce(room: &TestRoom, namespace: &str) -> Self {
        let namespace = elements(namespace);
        let announcement = within(room.peer.announce(&namespace)).await.unwrap();
        Self {
            peer: room.peer.clone(),
            namespace,
            announcement,
            tracks: HashMap::new(),
            action_seq: 0,
        }
    }

    pub(super) async fn publish_tracks(&mut self) {
        for kind in [TrackKind::Action] {
            let options = PublishTrackOptions {
                publish: true,
                priority: kind.priority(),
                ..PublishTrackOptions::default()
            };
            let writer = within(
                self.peer
                    .publish_track(&self.namespace, kind.name(), options),
            )
            .await
            .unwrap();
            self.tracks.insert(kind, writer);
        }
    }

    pub(super) async fn leave(&self) {
        within(self.announcement.close()).await.unwrap();
    }

    pub(super) async fn send(&self, kind: TrackKind, data: impl Serialize) {
        let payload = encode_object(&Record { t: now_ms(), data }).unwrap();
        self.tracks[&kind]
            .write(Bytes::from(payload), true, ExtensionHeaders::default())
            .await
            .unwrap();
    }

    pub(super) async fn send_fresh_action(&mut self, values: Vec<f64>) {
        self.action_seq += 1;
        let action = crate::record::Action {
            seq: self.action_seq,
            basis: now_ms(),
            dt_ms: 20,
            actions: vec![values],
        };
        self.send(TrackKind::Action, action).await;
    }
}

/// Stands in for the relay: a keyed driver's broadcast publishes its catalog
/// to the robot's session, which reads only `action`.
struct AcceptCatalog {
    session: Arc<client::Session>,
}

impl EventHandler for AcceptCatalog {
    fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
        Box::pin(async move {
            match event {
                SessionEvent::Publish(handler)
                    if handler.track_name.to_str() == Some("catalog") =>
                {
                    handler.accept_data_receiver().await;
                    if let Ok(subscription) = handler
                        .ok(0, FilterType::LargestObject, handler.forward)
                        .await
                    {
                        let session = self.session.clone();
                        tokio::spawn(async move {
                            if let Ok(receiver) = session
                                .subscriber()
                                .accept_data_receiver(&subscription)
                                .await
                            {
                                let mut reader = TrackReader::new(receiver);
                                while let Ok(Some(_)) = reader.next_object().await {}
                            }
                        });
                    }
                    None
                }
                event => Some(event),
            }
        })
    }
}

pub(super) fn test_keys() -> NamespaceKeys {
    NamespaceKeys::new(
        secure_objects::KeyId::new(1),
        secure_objects::TrackBaseKey::from_bytes(
            secure_objects::CipherSuite::Aes128GcmSha256_128,
            &[1; 16],
        )
        .unwrap(),
    )
}

pub(super) struct KeyedTestDriver {
    driver: crate::Driver,
    _broadcast: Broadcast,
}

impl KeyedTestDriver {
    pub(super) async fn join(room: &TestRoom, namespace: &str, keys: NamespaceKeys) -> Self {
        let broadcast = Broadcast::with_keys(&room.peer, elements(namespace), keys).unwrap();
        let driver = within(crate::Driver::offer(&broadcast)).await.unwrap();
        Self {
            driver,
            _broadcast: broadcast,
        }
    }

    pub(super) async fn send_fresh_action(&self, values: Vec<f64>) {
        within(self.driver.send(now_ms(), 20, vec![values]))
            .await
            .unwrap();
    }
}

pub(super) async fn next_record<D: DeserializeOwned>(subscription: &Subscription) -> D {
    let object = within(subscription.next())
        .await
        .unwrap()
        .expect("the track ended");
    decode_object::<D>(&object.payload).unwrap().remove(0).data
}
