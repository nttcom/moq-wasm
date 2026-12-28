use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use app_registry::testing::TemporaryRegistryFile;
use moqt::{
    AuthorizationToken, Endpoint, NATIVE, RequestErrorCode, Session, SessionEvent,
    TerminationErrorCode, TrackNamespace,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::FilterType,
};
use tokio::sync::{mpsc, oneshot};
use tracing::subscriber::DefaultGuard;

use crate::{listen::StreamKeys, relay_target::RelayTarget};

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const KEY_ID: &str = "sk_0123456789abcdef0123456789abcdef";
pub(crate) const KEY_SECRET: &str = "c2VjcmV0LXNlY3JldC1zZWNyZXQtc2Vj";
pub(crate) const KEY_NAMESPACE: &str = "cameras/front";

pub(crate) fn registry_json(app_secret: &str) -> serde_json::Value {
    serde_json::json!([{
        "appId": "app-1",
        "secret": app_secret,
        "isRelay": false,
        "streamKeys": [{
            "keyId": KEY_ID,
            "secret": KEY_SECRET,
            "namespace": KEY_NAMESPACE,
            "createdAt": 1,
        }],
    }])
}

pub(crate) fn keyed_registry(app_secret: &str) -> (TemporaryRegistryFile, StreamKeys) {
    let file = TemporaryRegistryFile::new();
    file.put(&registry_json(app_secret));
    let keys = StreamKeys::new(file.store());
    (file, keys)
}

pub(crate) struct TestRelay {
    pub(crate) url: String,
    pub(crate) session: oneshot::Receiver<Arc<Session>>,
    pub(crate) authorization_tokens: oneshot::Receiver<Vec<AuthorizationToken>>,
    /// The namespaces of the PUBLISH_NAMESPACE requests the relay accepted.
    pub(crate) namespaces: mpsc::UnboundedReceiver<TrackNamespace>,
}

pub(crate) fn self_signed_cert(name: &str) -> CertificateFiles {
    let dir =
        std::env::temp_dir().join(format!("ingest-gateway-test-{name}-{}", std::process::id()));
    write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap()
}

fn relay_endpoint(name: &str) -> (Endpoint<NATIVE>, String) {
    let CertificateFiles {
        cert_path,
        key_path,
    } = self_signed_cert(name);
    let endpoint = Endpoint::<NATIVE>::create_server(&ServerConfig {
        port: 0,
        cert_path,
        key_path,
        keep_alive_interval_sec: 5,
        versions: moqt::DEFAULT_VERSIONS.to_vec(),
        max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
    })
    .unwrap();
    let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
    (endpoint, url)
}

fn relay_target(url: &str) -> RelayTarget {
    RelayTarget {
        url: url.to_string(),
        auth_token: None,
        verify_certificate: false,
        temporary_apps_url: None,
    }
}

impl TestRelay {
    pub(crate) fn spawn(name: &str) -> Self {
        let (endpoint, url) = relay_endpoint(name);
        let (session_sender, session) = oneshot::channel();
        let (authorization_tokens_sender, authorization_tokens) = oneshot::channel();
        let (namespace_sender, namespaces) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let _ = authorization_tokens_sender.send(handshake.authorization_tokens().to_vec());
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            let _ = session_sender.send(session.clone());
            serve_publishers(&session, Some(namespace_sender)).await;
        });
        Self {
            url,
            session,
            authorization_tokens,
            namespaces,
        }
    }

    pub(crate) fn target(&self) -> RelayTarget {
        relay_target(&self.url)
    }
}

pub(crate) enum Refuse {
    /// Serves every connection, to count the sessions opened.
    Nothing,
    /// Closes each connection at CLIENT_SETUP with the code: `UNAUTHORIZED`
    /// refuses the token, `INTERNAL_ERROR` is a relay that could not verify it.
    ClientSetup(TerminationErrorCode),
    /// Answers each PUBLISH_NAMESPACE with the code.
    PublishNamespace(RequestErrorCode),
    /// Refuses each QUIC handshake, as a relay shutting down does.
    Connections,
    /// Closes the first, third, … connection at CLIENT_SETUP with the code and
    /// serves the others.
    EveryOtherClientSetup(TerminationErrorCode),
}

/// A relay that turns callers away.
pub(crate) struct RefusingRelay {
    url: String,
    /// One message per CLIENT_SETUP.
    pub(crate) client_setups: mpsc::UnboundedReceiver<()>,
}

impl RefusingRelay {
    pub(crate) fn spawn(name: &str, refuse: Refuse) -> Self {
        let (endpoint, url) = relay_endpoint(name);
        let (client_setup_sender, client_setups) = mpsc::unbounded_channel();
        if let Refuse::Connections = refuse {
            endpoint.refuse_new_connections();
        }
        tokio::spawn(async move {
            let mut connections = 0_u64;
            while let Ok(accepting) = endpoint.accept().await {
                let Ok(handshake) = accepting.await else {
                    continue;
                };
                let _ = client_setup_sender.send(());
                connections += 1;
                match refuse {
                    Refuse::ClientSetup(code) => handshake.reject(code, "refused").await,
                    Refuse::PublishNamespace(code) => {
                        let Ok(session) = handshake.accept(&tracing::Span::current()).await else {
                            continue;
                        };
                        tokio::spawn(refuse_publish_namespaces(session, code));
                    }
                    Refuse::Connections => {}
                    Refuse::Nothing => {
                        let Ok(session) = handshake.accept(&tracing::Span::current()).await else {
                            continue;
                        };
                        tokio::spawn(async move { serve_publishers(&session, None).await });
                    }
                    Refuse::EveryOtherClientSetup(code) if connections % 2 == 1 => {
                        handshake.reject(code, "refused").await
                    }
                    Refuse::EveryOtherClientSetup(_) => {
                        let Ok(session) = handshake.accept(&tracing::Span::current()).await else {
                            continue;
                        };
                        tokio::spawn(async move { serve_publishers(&session, None).await });
                    }
                }
            }
        });
        Self { url, client_setups }
    }

    pub(crate) fn target(&self) -> RelayTarget {
        relay_target(&self.url)
    }
}

async fn serve_publishers(
    session: &Session,
    namespace_sender: Option<mpsc::UnboundedSender<TrackNamespace>>,
) {
    while let Ok(event) = session.receive_event().await {
        match event {
            SessionEvent::PublishNamespace(handler) => {
                if let Some(sender) = &namespace_sender {
                    let _ = sender.send(handler.track_namespace.clone());
                }
                tokio::spawn(async move { handler.ok().await });
            }
            SessionEvent::Publish(handler) => {
                tokio::spawn(async move {
                    handler
                        .ok(0, FilterType::LargestObject, handler.forward)
                        .await
                });
            }
            _ => {}
        }
    }
}

async fn refuse_publish_namespaces(session: Session, code: RequestErrorCode) {
    while let Ok(event) = session.receive_event().await {
        if let SessionEvent::PublishNamespace(handler) = event {
            let _ = handler.error(code, "refused".to_string()).await;
        }
    }
}

pub(crate) fn token_values(tokens: &[AuthorizationToken]) -> Vec<&[u8]> {
    tokens
        .iter()
        .filter_map(|token| match token {
            AuthorizationToken::UseValue { token_value, .. } => Some(token_value.as_ref()),
            _ => None,
        })
        .collect()
}

#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// Captures the `DEBUG` and higher logs of this thread, which runs every
    /// task of a `#[tokio::test]`, until the guard drops.
    pub(crate) fn start() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        (logs, telemetry_otlp::testing::set_default(subscriber))
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
