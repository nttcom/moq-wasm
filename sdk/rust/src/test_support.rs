use std::{sync::Arc, time::Duration};

use auth_token::{Claims, sign_token};
use bytes::Bytes;
use moqt::{
    AuthorizationToken, CertificateVerification, Endpoint, NATIVE, SessionEvent, TrackReader,
    Version,
    object::ExtensionHeaders,
    publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::{FilterType, SubscribeOption},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};

use crate::{ConnectOptions, Session, connect};

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A draft-14 relay for one session. It answers the session's
/// PUBLISH_NAMESPACE and SUBSCRIBE_NAMESPACE, echoes the session's
/// namespaces back once it subscribed to namespaces, as a relay does
/// (draft-14 §6.1), accepts every PUBLISH, serves SUBSCRIBEs from `origin`,
/// and hands the namespace requests, PUBLISHes, PUBLISH_DONEs and
/// TRACK_STATUS tokens it receives to `next_request`.
pub(crate) struct TestRelay {
    url: String,
    session_receiver: Option<oneshot::Receiver<Arc<moqt::Session>>>,
    session: Option<Arc<moqt::Session>>,
    request_receiver: mpsc::UnboundedReceiver<String>,
    /// The PUBLISHes the relay accepted, in order.
    published_receiver: mpsc::UnboundedReceiver<moqt::Subscription>,
    origin: OriginalPublisher,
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
                        let _ = request_sender.send(format!("PUBLISH_NAMESPACE {namespace}"));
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
                            handler.track_namespace
                        ));
                    }
                    SessionEvent::SubscribeNameSpace(handler) => {
                        let _ = request_sender.send(format!(
                            "SUBSCRIBE_NAMESPACE {}",
                            handler.track_namespace_prefix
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
                            handler.track_namespace, handler.track_name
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
                            handler.track_namespace(),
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
            origin,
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

    /// Publishes `namespace` to the session, as another publisher behind
    /// the relay would.
    pub(crate) async fn publish_namespace(&mut self, namespace: &str) {
        let session = self.session().await;
        session
            .publisher()
            .publish_namespace(namespace.to_string())
            .await
            .unwrap();
    }

    pub(crate) async fn publish_namespace_done(&mut self, namespace: &str) {
        let session = self.session().await;
        session
            .publisher()
            .publish_namespace_done(namespace.to_string())
            .await
            .unwrap();
    }

    /// Writes an object of the track the relay serves, in a new group when
    /// `new_group`.
    pub(crate) async fn write(
        &self,
        namespace: &str,
        track_name: &str,
        payload: &[u8],
        new_group: bool,
    ) {
        self.origin
            .ensure_track(namespace, track_name, 0, Retention::For(TEST_TIMEOUT))
            .await;
        let object = OutgoingObject {
            group: if new_group {
                GroupBoundary::Next
            } else {
                GroupBoundary::Within
            },
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::copy_from_slice(payload),
        };
        self.origin
            .write(namespace, track_name, object)
            .await
            .unwrap();
    }

    /// Sends `PUBLISH_DONE` for the track; a later `write` serves it again.
    pub(crate) async fn end_track(&self, namespace: &str, track_name: &str) {
        self.origin.end_track(namespace, track_name).await.unwrap();
    }

    /// Subscribes to the track the session publishes, as a downstream
    /// subscriber behind the relay would.
    pub(crate) async fn subscribe(
        &mut self,
        namespace: &str,
        track_name: &str,
    ) -> moqt::Subscription {
        let session = self.session().await;
        let mut subscriber = session.subscriber();
        let subscribing = subscriber.subscribe(
            namespace.to_string(),
            track_name.to_string(),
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

    pub(crate) async fn unsubscribe(&mut self, subscription: &moqt::Subscription) {
        let session = self.session().await;
        session
            .subscriber()
            .unsubscribe(subscription)
            .await
            .unwrap();
    }

    /// Subscribes to the track, runs `write` once the SUBSCRIBE is answered
    /// and returns the first object's payload.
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
                namespace.to_string(),
                track_name.to_string(),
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

pub(crate) fn signed_token(app_id: &str, exp: Option<u64>) -> String {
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

/// A server config with a self-signed certificate under a directory named
/// after `name`, so tests running in parallel do not share one.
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
    }
}

/// An HTTP server that answers every request with `status` and keeps the
/// JSON body of each, standing in for the observability server.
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
