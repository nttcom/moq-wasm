use anyhow::{Context, Result};
use moq_wasm::{GroupStartOptions, Session, Subscription, media::Catalog};
use tokio::io::AsyncWriteExt;
use tracing::info;

use crate::cli::SubscribeArgs;
use crate::track::FullTrackName;
use crate::transport::{connect_relay, run_until_closed};

const CATALOG_TRACK_NAME: &str = "catalog";

pub async fn run(args: SubscribeArgs) -> Result<()> {
    let session = connect_relay(&args.relay).await?;
    run_until_closed(&session, watch(&session, &args.track)).await
}

async fn watch(session: &Session, track: &FullTrackName) -> Result<()> {
    let (media, first) = subscribe_media(session, track).await?;
    let mut out = tokio::io::stdout();
    if let Some(payload) = first {
        out.write_all(&payload).await?;
        out.flush().await?;
    }
    // Keeps the listener registered while the loop body writes objects: tokio
    // drops a SIGINT that arrives while none is registered.
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            object = media.next() => match object {
                Ok(Some(object)) => {
                    out.write_all(&object.payload).await?;
                    out.flush().await?;
                }
                Ok(None) => return Ok(()),
                Err(error) => return Err(error.context("the track is malformed")),
            },
            _ = &mut ctrl_c => {
                info!("received ctrl-c, shutting down");
                return Ok(());
            }
        }
    }
}

async fn subscribe_media(
    session: &Session,
    track: &FullTrackName,
) -> Result<(Subscription, Option<Vec<u8>>)> {
    let namespace = &track.namespace.0;
    let track_namespace = namespace.join("/");
    if track.name == CATALOG_TRACK_NAME {
        let media = session
            .subscribe_group_start(namespace, &track.name, 0, GroupStartOptions::default())
            .await
            .with_context(|| format!("failed to subscribe {track_namespace}/{}", track.name))?;
        info!(track_namespace, track_name = track.name, "subscribed");
        let first = media
            .next()
            .await?
            .context("catalog track ended before any object")?;
        let catalog = Catalog::parse(&first.payload).context("catalog is not MSF JSON")?;
        describe_track(&catalog, &track.name);
        return Ok((media, Some(first.payload.to_vec())));
    }
    let catalogs = session
        .subscribe_current_group(namespace, CATALOG_TRACK_NAME, GroupStartOptions::default())
        .await
        .with_context(|| format!("failed to subscribe {track_namespace}/{CATALOG_TRACK_NAME}"))?;
    let media = session
        .subscribe_group_start(namespace, &track.name, 0, GroupStartOptions::default())
        .await
        .with_context(|| format!("failed to subscribe {track_namespace}/{}", track.name))?;
    info!(track_namespace, track_name = track.name, "subscribed");

    let catalog = catalogs
        .next()
        .await?
        .context("catalog track ended before any object")?;
    let catalog = Catalog::parse(&catalog.payload).context("catalog is not MSF JSON")?;
    describe_track(&catalog, &track.name);
    Ok((media, None))
}

fn describe_track(catalog: &Catalog, track_name: &str) {
    let Some(track) = catalog
        .tracks()
        .iter()
        .find(|track| track.name == track_name)
    else {
        info!(track_name, "the catalog does not list the track");
        return;
    };
    info!(
        track_name,
        packaging = ?track.packaging,
        codec = track.codec.as_deref().unwrap_or("-"),
        "catalog resolved"
    );
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use moq_wasm::{CertificateVerification, ConnectOptions, Retention};
    use moqt::{
        Endpoint, NATIVE, SessionEvent, TrackName, TrackNamespace, Version,
        publish::{GroupBoundary, OriginalPublisher, OutgoingObject},
        server::{CertificateFiles, ServerConfig, write_self_signed_cert},
    };

    use super::*;
    use crate::track::Namespace;

    const PAYLOAD_ONE: &[u8] = br#"{"version":"draft-02","tracks":[]}"#;
    const PAYLOAD_TWO: &[u8] = b"{\"version\":\"draft-02\",\"tracks\":[]}\n";

    #[derive(Default)]
    struct Subscriptions {
        live: HashMap<String, usize>,
        peak: HashMap<String, usize>,
        requests: HashMap<u64, String>,
    }

    async fn connect_to_catalog_relay(name: &str) -> (Session, Arc<Mutex<Subscriptions>>) {
        let dir = std::env::temp_dir().join(format!("moq-cli-{name}-{}", std::process::id()));
        let CertificateFiles {
            cert_path,
            key_path,
        } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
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
        let track_name = TrackName::from(CATALOG_TRACK_NAME);
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(
                &namespace,
                &track_name,
                0,
                Retention::For(Duration::from_secs(60)),
            )
            .await
            .unwrap();
        origin
            .write(
                &namespace,
                &track_name,
                OutgoingObject::plain(GroupBoundary::Next, PAYLOAD_ONE.into()),
            )
            .await
            .unwrap();
        origin
            .write(
                &namespace,
                &track_name,
                OutgoingObject::plain(GroupBoundary::Within, PAYLOAD_TWO.into()),
            )
            .await
            .unwrap();

        let subscriptions = Arc::new(Mutex::new(Subscriptions::default()));
        let recorded = subscriptions.clone();
        let serving = origin.clone();
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            while let Ok(event) = session.receive_event().await {
                let event = match event {
                    SessionEvent::Subscribe(handler) => {
                        let name = handler.track_name.to_str().unwrap_or_default().to_string();
                        let mut state = recorded.lock().unwrap();
                        state.requests.insert(handler.request_id(), name.clone());
                        let live = {
                            let live = state.live.entry(name.clone()).or_default();
                            *live += 1;
                            *live
                        };
                        let peak = state.peak.entry(name).or_default();
                        *peak = (*peak).max(live);
                        drop(state);
                        SessionEvent::Subscribe(handler)
                    }
                    SessionEvent::Unsubscribe(handler) => {
                        let mut state = recorded.lock().unwrap();
                        if let Some(name) = state.requests.remove(&handler.subscribe_id())
                            && let Some(live) = state.live.get_mut(&name)
                        {
                            *live = live.saturating_sub(1);
                        }
                        drop(state);
                        SessionEvent::Unsubscribe(handler)
                    }
                    other => other,
                };
                let _ = serving.handle(event).await;
            }
        });

        let options = ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..ConnectOptions::default()
        };
        let session = moq_wasm::connect(&url, options).await.unwrap();
        (session, subscriptions)
    }

    #[tokio::test]
    async fn subscribing_to_the_catalog_track_keeps_one_subscription_and_its_first_object() {
        // Arrange
        let (session, subscriptions) = connect_to_catalog_relay("catalog-track").await;
        let track = FullTrackName {
            namespace: Namespace(vec!["anon".into(), "test".into()]),
            name: CATALOG_TRACK_NAME.into(),
        };

        // Act
        let (media, first) = subscribe_media(&session, &track).await.unwrap();
        let second = media.next().await.unwrap().unwrap();

        // Assert
        let state = subscriptions.lock().unwrap();
        assert_eq!(state.peak.get(CATALOG_TRACK_NAME), Some(&1));
        assert_eq!(first.as_deref(), Some(PAYLOAD_ONE));
        assert_eq!(&second.payload[..], PAYLOAD_TWO);
    }
}
