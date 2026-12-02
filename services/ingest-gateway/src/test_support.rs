use std::{sync::Arc, time::Duration};

use moqt::{
    AuthorizationToken, Endpoint, NATIVE, Session, SessionEvent,
    server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    subscribe::FilterType,
};
use tokio::sync::oneshot;

use crate::{relay_target::RelayTarget, token_renewal::TokenRenewal};

pub(crate) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// A relay that accepts one session and answers its PUBLISH_NAMESPACE and
/// PUBLISH.
pub(crate) struct TestRelay {
    pub(crate) url: String,
    pub(crate) session: oneshot::Receiver<Arc<Session>>,
    /// The AUTHORIZATION TOKEN parameters of the session's CLIENT_SETUP.
    pub(crate) authorization_tokens: oneshot::Receiver<Vec<AuthorizationToken>>,
}

impl TestRelay {
    /// `name` keeps the relay's certificate apart from other tests'.
    pub(crate) fn spawn(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("ingest-gateway-test-{name}-{}", std::process::id()));
        let CertificateFiles {
            cert_path,
            key_path,
        } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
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

    /// This relay without a token, trusting its self-signed certificate.
    pub(crate) fn target(&self) -> RelayTarget {
        RelayTarget {
            url: self.url.clone(),
            auth_token: None,
            verify_certificate: false,
            token_renewal: TokenRenewal::new(None),
        }
    }
}
