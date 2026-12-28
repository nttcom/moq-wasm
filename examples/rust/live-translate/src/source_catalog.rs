use std::time::Duration;

use anyhow::{Context, Result};
use moq_wasm::{
    Session,
    media::{Catalog, Catalogs, RemoteBroadcast},
};
use tokio::{sync::mpsc, task::JoinHandle};

const SUBSCRIBE_ATTEMPTS: u32 = 5;
const SUBSCRIBE_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Follows the source broadcast's catalog: the one the relay caches when the
/// subscription starts, then every one the source publishes after it. The
/// browser publisher lists each track only once its encoder runs, so the
/// first catalog may lack the video or the audio.
pub(crate) struct SourceCatalog {
    join_handle: JoinHandle<()>,
}

impl SourceCatalog {
    pub(crate) fn run(
        session: &Session,
        source: RemoteBroadcast,
        catalog_sender: mpsc::UnboundedSender<Catalog>,
    ) -> Self {
        let join_handle = tokio::spawn(session.scoped(async move {
            if let Err(error) = follow(&source, &catalog_sender).await {
                let track_namespace = source.namespace().join("/");
                tracing::warn!(track_namespace, ?error, "source catalog ended");
            }
        }));
        Self { join_handle }
    }
}

impl Drop for SourceCatalog {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

async fn follow(
    source: &RemoteBroadcast,
    catalog_sender: &mpsc::UnboundedSender<Catalog>,
) -> Result<()> {
    loop {
        let mut catalogs = subscribe_with_retry(source).await?;
        let error = loop {
            match catalogs.next().await {
                Ok(Some(catalog)) => {
                    if catalog_sender.send(catalog).is_err() {
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(error) => break error,
            }
        };
        drop(catalogs);
        let track_namespace = source.namespace().join("/");
        tracing::warn!(
            track_namespace,
            ?error,
            "source catalog failed, subscribing again"
        );
        tokio::time::sleep(SUBSCRIBE_RETRY_DELAY).await;
    }
}

/// The catalog track is published a moment after the namespace, so the first
/// SUBSCRIBE may be refused.
async fn subscribe_with_retry(source: &RemoteBroadcast) -> Result<Catalogs> {
    let mut attempt = 1;
    loop {
        match source.catalogs().await {
            Ok(catalogs) => return Ok(catalogs),
            Err(error) if attempt < SUBSCRIBE_ATTEMPTS => {
                let track_namespace = source.namespace().join("/");
                tracing::info!(
                    track_namespace,
                    attempt,
                    ?error,
                    "source catalog not ready, retrying"
                );
                attempt += 1;
                tokio::time::sleep(SUBSCRIBE_RETRY_DELAY).await;
            }
            Err(error) => return Err(error).context("subscribe to the source catalog"),
        }
    }
}

#[cfg(test)]
mod tests {
    use moq_wasm::{
        CertificateVerification, ConnectOptions,
        media::{WatchOptions, watch_broadcasts},
    };
    use moqt::{
        Endpoint, NATIVE, SessionEvent, TrackName, TrackNamespace, Version,
        publish::{GroupBoundary, OriginalPublisher, OutgoingObject, Retention},
        server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    };

    use super::*;

    async fn within<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("timed out")
    }

    #[tokio::test]
    async fn a_catalog_it_cannot_read_leaves_the_source_followed() {
        // Arrange: a source whose catalog is followed
        let directory = std::env::temp_dir().join(format!("live-translate-{}", std::process::id()));
        let CertificateFiles {
            cert_path,
            key_path,
        } = write_self_signed_cert(&directory, &["localhost", "127.0.0.1"]).unwrap();
        let endpoint = Endpoint::<NATIVE>::create_server(&ServerConfig {
            port: 0,
            cert_path,
            key_path,
            keep_alive_interval_sec: 5,
            versions: vec![Version::Draft18],
            max_concurrent_bidi_streams: moqt::DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            connection_receive_window: moqt::DEFAULT_CONNECTION_RECEIVE_WINDOW,
        })
        .unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        let namespace = TrackNamespace::from(["anon", "test"]);
        let name = TrackName::from("catalog");
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(&namespace, &name, 0, Retention::NewestOnly)
            .await
            .unwrap();
        let write = async |payload: &'static [u8]| {
            let object = OutgoingObject::plain(GroupBoundary::Next, payload.into());
            origin.write(&namespace, &name, object).await.unwrap();
        };
        let readable: &[u8] = br#"{"version":"draft-02","tracks":[]}"#;
        write(readable).await;
        let serving = origin.clone();
        let (subscribe_sender, mut subscribes) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::SubscribeNameSpace(handler) => {
                        handler.ok().await.unwrap();
                        let publisher = session.publisher();
                        let namespace = TrackNamespace::from(["anon", "test"]);
                        tokio::spawn(async move { publisher.publish_namespace(namespace).await });
                    }
                    event => {
                        if matches!(event, SessionEvent::Subscribe(_)) {
                            let _ = subscribe_sender.send(());
                        }
                        let _ = serving.handle(event).await;
                    }
                }
            }
        });
        let options = ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..ConnectOptions::default()
        };
        let session = within(moq_wasm::connect(&url, options)).await.unwrap();
        let (catalog_sender, mut catalogs) = mpsc::unbounded_channel();
        let watch = watch_broadcasts(&session, &["anon"], WatchOptions::default(), |source| {
            let follower = SourceCatalog::run(&session, source, catalog_sender.clone());
            async move {
                let _follower = follower;
                std::future::pending().await
            }
        });

        // Act
        let publish = async {
            within(catalogs.recv()).await.unwrap();
            within(subscribes.recv()).await.unwrap();
            write(br#"{"version":"draft-03","tracks":[]}"#).await;
            within(subscribes.recv())
                .await
                .expect("the source was not subscribed again");
            write(readable).await;
            within(catalogs.recv()).await
        };
        let followed = tokio::select! {
            result = session.scoped(watch) => panic!("stopped watching: {result:?}"),
            followed = publish => followed,
        };

        // Assert
        assert!(followed.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
