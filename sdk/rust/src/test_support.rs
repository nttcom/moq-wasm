#![cfg_attr(not(test), allow(dead_code))]

use std::{sync::Arc, time::Duration};

use auth_token::{Claims, sign_token};
use broadcast::{join_namespace, parse_namespace_path};
use bytes::Bytes;
use moqt::{
    AuthorizationToken, CertificateVerification, Endpoint, NATIVE, RequestErrorCode, SessionEvent,
    TerminationErrorCode, TrackName, TrackNamespace, TrackObject, TrackReader, Version,
    publish::OriginalPublisher,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::{FilterType, SubscribeOption},
};
use relay::{CacheConfig, RelayConfig, RelayServer};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};

use crate::{ConnectOptions, Session, connect};

pub const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// `namespace` in the form the tests compare: its UTF-8 fields joined.
fn path(namespace: &TrackNamespace) -> String {
    join_namespace(&namespace.utf8_fields().expect("test namespaces are UTF-8"))
}

pub(crate) struct TestRelay {
    url: String,
    session_receiver: Option<oneshot::Receiver<Arc<moqt::Session>>>,
    session: Option<Arc<moqt::Session>>,
    request_receiver: mpsc::UnboundedReceiver<String>,
    /// The PUBLISHes the relay accepted, in order.
    published_receiver: mpsc::UnboundedReceiver<moqt::Subscription>,
}

impl TestRelay {
    pub(crate) fn spawn(name: &str) -> Self {
        let endpoint = Endpoint::<NATIVE>::create_server(&self_signed_server_config(name)).unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let (session_sender, session_receiver) = oneshot::channel();
        let (request_sender, request_receiver) = mpsc::unbounded_channel();
        let (published_sender, published_receiver) = mpsc::unbounded_channel();
        let origin = OriginalPublisher::default();
        let serving = origin.clone();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            let _ = session_sender.send(session.clone());
            let (watching_sender, watching_receiver) = watch::channel(false);
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => {
                        let namespace = handler.track_namespace.clone();
                        let _ =
                            request_sender.send(format!("PUBLISH_NAMESPACE {}", path(&namespace)));
                        let session = session.clone();
                        let mut watching = watching_receiver.clone();
                        tokio::spawn(async move {
                            handler.ok().await.unwrap();
                            if watching.wait_for(|watching| *watching).await.is_ok() {
                                let _ = session.publisher().publish_namespace(namespace).await;
                            }
                        });
                    }
                    SessionEvent::PublishNamespaceDone(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH_NAMESPACE_DONE {}",
                            path(&handler.track_namespace)
                        ));
                    }
                    SessionEvent::SubscribeNameSpace(handler) => {
                        let _ = request_sender.send(format!(
                            "SUBSCRIBE_NAMESPACE {}",
                            path(&handler.track_namespace_prefix)
                        ));
                        handler.ok().await.unwrap();
                        watching_sender.send_replace(true);
                    }
                    SessionEvent::PublishDone(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH_DONE {} {:?}",
                            handler.request_id(),
                            handler.status_code()
                        ));
                    }
                    SessionEvent::Publish(handler) => {
                        let _ = request_sender.send(format!(
                            "PUBLISH {}/{}",
                            path(&handler.track_namespace),
                            handler
                                .track_name
                                .to_str()
                                .expect("test track names are UTF-8")
                        ));
                        let published_sender = published_sender.clone();
                        tokio::spawn(async move {
                            handler.accept_data_receiver().await;
                            if let Ok(subscription) = handler
                                .ok(0, FilterType::LargestObject, handler.forward)
                                .await
                            {
                                let _ = published_sender.send(subscription);
                            }
                        });
                    }
                    SessionEvent::TrackStatus(handler) => {
                        let tokens: Vec<_> = handler
                            .authorization_tokens()
                            .iter()
                            .filter_map(|token| match token {
                                AuthorizationToken::UseValue { token_value, .. } => {
                                    Some(String::from_utf8_lossy(token_value).into_owned())
                                }
                                _ => None,
                            })
                            .collect();
                        let _ = request_sender.send(format!(
                            "TRACK_STATUS {} {}",
                            path(handler.track_namespace()),
                            tokens.join(",")
                        ));
                        serving.handle(SessionEvent::TrackStatus(handler)).await;
                    }
                    SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => break,
                    event => {
                        serving.handle(event).await;
                    }
                }
            }
        });
        Self {
            url,
            session_receiver: Some(session_receiver),
            session: None,
            request_receiver,
            published_receiver,
        }
    }

    pub(crate) async fn connect(&self) -> Session {
        self.connect_with(ConnectOptions::default()).await
    }

    pub(crate) async fn connect_with(&self, options: ConnectOptions) -> Session {
        let options = ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..options
        };
        connect(&self.url, options).await.unwrap()
    }

    pub(crate) async fn next_request(&mut self) -> String {
        tokio::time::timeout(TEST_TIMEOUT, self.request_receiver.recv())
            .await
            .expect("no request arrived")
            .expect("the relay stopped")
    }

    pub(crate) async fn publish_namespace(&mut self, namespace: &str) {
        self.publish_track_namespace(parse_namespace_path(namespace))
            .await;
    }

    pub(crate) async fn publish_track_namespace(&mut self, namespace: TrackNamespace) {
        let session = self.session().await;
        session
            .publisher()
            .publish_namespace(namespace)
            .await
            .unwrap();
    }

    pub(crate) async fn publish_namespace_done(&mut self, namespace: &str) {
        let session = self.session().await;
        session
            .publisher()
            .publish_namespace_done(parse_namespace_path(namespace))
            .await
            .unwrap();
    }

    pub(crate) async fn subscribe(
        &mut self,
        namespace: &str,
        track_name: &str,
    ) -> moqt::Subscription {
        let session = self.session().await;
        let mut subscriber = session.subscriber();
        let subscribing = subscriber.subscribe(
            parse_namespace_path(namespace),
            TrackName::from(track_name),
            SubscribeOption::default(),
        );
        tokio::time::timeout(TEST_TIMEOUT, subscribing)
            .await
            .expect("no SUBSCRIBE_OK arrived")
            .unwrap()
    }

    /// Waits for the relay to accept the PUBLISH of the track and returns it.
    pub(crate) async fn published(&mut self, track_name: &str) -> moqt::Subscription {
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                let subscription = self.published_receiver.recv().await.unwrap();
                if subscription.track_name() == track_name {
                    return subscription;
                }
            }
        })
        .await
        .expect("no PUBLISH of the track was accepted")
    }

    /// The next object of a track `published` returned, as it arrived.
    pub(crate) async fn next_published_object(
        &mut self,
        subscription: &moqt::Subscription,
    ) -> TrackObject {
        let session = self.session().await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = session
                .subscriber()
                .accept_data_receiver(subscription)
                .await
                .unwrap();
            TrackReader::new(receiver)
                .next_object()
                .await
                .unwrap()
                .unwrap()
        })
        .await
        .expect("no object of the published track arrived")
    }

    pub(crate) async fn unsubscribe(&mut self, subscription: &moqt::Subscription) {
        let session = self.session().await;
        session
            .subscriber()
            .unsubscribe(subscription)
            .await
            .unwrap();
    }

    pub(crate) async fn next_object_after(
        &mut self,
        namespace: &str,
        track_name: &str,
        write: impl Future<Output = ()>,
    ) -> Bytes {
        let session = self.session().await;
        let mut subscriber = session.subscriber();
        let subscription = subscriber
            .subscribe(
                parse_namespace_path(namespace),
                TrackName::from(track_name),
                SubscribeOption::default(),
            )
            .await
            .unwrap();
        write.await;
        tokio::time::timeout(TEST_TIMEOUT, async {
            let receiver = subscriber
                .accept_data_receiver(&subscription)
                .await
                .unwrap();
            TrackReader::new(receiver)
                .next_object()
                .await
                .unwrap()
                .unwrap()
                .payload
        })
        .await
        .expect("no object arrived")
    }

    async fn session(&mut self) -> Arc<moqt::Session> {
        if let Some(receiver) = self.session_receiver.take() {
            self.session = Some(receiver.await.unwrap());
        }
        self.session.clone().unwrap()
    }
}

/// A `services/relay` relay running in this test's runtime, with neither
/// authentication nor Redis, so sessions it connects reach each other
/// through the real relay. It stops when the test's runtime ends.
pub struct LocalRelay {
    url: String,
}

impl LocalRelay {
    pub async fn spawn(name: &str) -> Self {
        let ServerConfig {
            cert_path,
            key_path,
            ..
        } = self_signed_server_config(name);
        let config = RelayConfig {
            relay_id: format!("relay-{name}"),
            advertise_host: "127.0.0.1".to_string(),
            public_host: "127.0.0.1".to_string(),
            port: 0,
            inner_port: 0,
            inner_certificate_verification: CertificateVerification::Disabled,
            redis_url: None,
            drain_timeout: TEST_TIMEOUT,
            auth: None,
            cache: CacheConfig::default(),
            disk_cache: None,
            fetch_fill_timeout: TEST_TIMEOUT,
            rendezvous_timeout: TEST_TIMEOUT,
            moqt_versions: moqt::DEFAULT_VERSIONS.to_vec(),
        };
        let server = RelayServer::new_with_config(&key_path, &cert_path, config)
            .await
            .unwrap();
        let transport = server.spawn_client_transport::<NATIVE>(0).unwrap();
        let url = format!("moqt://127.0.0.1:{}", transport.local_port);
        tokio::spawn(async move {
            let _serving = (server, transport);
            std::future::pending::<()>().await
        });
        Self { url }
    }

    pub async fn connect(&self) -> Session {
        let options = ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..ConnectOptions::default()
        };
        connect(&self.url, options).await.unwrap()
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

/// What a `RefusingRelay` refuses.
#[derive(Debug, Clone, Copy)]
pub enum Refusal {
    /// The connection, with UNAUTHORIZED before SERVER_SETUP.
    Connect,
    /// PUBLISH_NAMESPACE and SUBSCRIBE_NAMESPACE, with UNAUTHORIZED.
    Namespaces,
}

/// A relay that refuses one session on purpose.
pub struct RefusingRelay {
    url: String,
}

impl RefusingRelay {
    pub fn spawn(name: &str, refusal: Refusal) -> Self {
        let endpoint = Endpoint::<NATIVE>::create_server(&self_signed_server_config(name)).unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            if let Refusal::Connect = refusal {
                handshake
                    .reject(TerminationErrorCode::Unauthorized, "bad token")
                    .await;
                return;
            }
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            let code = RequestErrorCode::Unauthorized;
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => {
                        handler
                            .error(code, "not allowed".to_string())
                            .await
                            .unwrap();
                    }
                    SessionEvent::SubscribeNameSpace(handler) => {
                        handler
                            .error(code, "not allowed".to_string())
                            .await
                            .unwrap();
                    }
                    SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => break,
                    _ => {}
                }
            }
        });
        Self { url }
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

pub fn signed_token(app_id: &str, exp: Option<u64>) -> String {
    let claims = Claims {
        app_id: app_id.to_string(),
        publish: None,
        subscribe: None,
        bots: None,
        calls: None,
        iat: None,
        exp,
        relay_id: None,
    };
    sign_token(&claims, "secret").unwrap()
}

fn self_signed_server_config(name: &str) -> ServerConfig {
    let dir = std::env::temp_dir().join(format!("moq-wasm-test-{name}-{}", std::process::id()));
    let CertificateFiles {
        cert_path,
        key_path,
    } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
    ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: vec![Version::Draft14],
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
    }
}

pub(crate) struct FakeTelemetryServer {
    pub(crate) url: String,
    report_receiver: mpsc::UnboundedReceiver<serde_json::Value>,
}

impl FakeTelemetryServer {
    pub(crate) async fn spawn(status: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (report_sender, report_receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let report_sender = report_sender.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut content_length = 0;
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.unwrap() > 2 {
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            content_length = value.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; content_length];
                    stream.read_exact(&mut body).await.unwrap();
                    let _ = report_sender.send(serde_json::from_slice(&body).unwrap());
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        Self {
            url,
            report_receiver,
        }
    }

    pub(crate) fn reports(&mut self) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| self.report_receiver.try_recv().ok()).collect()
    }
}
