use std::{sync::Arc, time::Duration};

use moqt::{
    AuthorizationToken, Endpoint, NATIVE, Session, SessionEvent,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::FilterType,
};
use tokio::sync::oneshot;

use crate::relay_target::RelayTarget;

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct TestRelay {
    pub(crate) url: String,
    pub(crate) session: oneshot::Receiver<Arc<Session>>,
    pub(crate) authorization_tokens: oneshot::Receiver<Vec<AuthorizationToken>>,
}

pub(crate) fn self_signed_cert(name: &str) -> CertificateFiles {
    let dir =
        std::env::temp_dir().join(format!("ingest-gateway-test-{name}-{}", std::process::id()));
    write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap()
}

impl TestRelay {
    pub(crate) fn spawn(name: &str) -> Self {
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
        })
        .unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let (session_sender, session) = oneshot::channel();
        let (authorization_tokens_sender, authorization_tokens) = oneshot::channel();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let _ = authorization_tokens_sender.send(handshake.authorization_tokens().to_vec());
            let session = Arc::new(handshake.accept(&tracing::Span::current()).await.unwrap());
            let _ = session_sender.send(session.clone());
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => {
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
        });
        Self {
            url,
            session,
            authorization_tokens,
        }
    }

    pub(crate) fn target(&self) -> RelayTarget {
        RelayTarget {
            url: self.url.clone(),
            auth_token: None,
            verify_certificate: false,
            temporary_apps_url: None,
        }
    }
}
