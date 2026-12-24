use std::time::Duration;

use anyhow::{Context, Result, ensure};
use moqt::{
    ClientConfig, Endpoint, QUIC, Session, Subscription, TrackName, TrackNamespace, TrackReader,
    subscribe::SubscribeOption,
};
use msf::{CATALOG_TRACK_NAME, Catalog};

use crate::viewer_checks::{STEP_TIMEOUT, read_catalog_with_retry};

const SOURCE_TEXT_TRACK: &str = "text_ja";
/// Below the 10 s a relay waits for another relay's response.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// `--echo` writes one a second, and a language nobody wants stops after 5 s.
const TEXTS_PAST_THE_FIRST_LANGUAGE: usize = 10;

/// One viewer on each relay, with the translator on the first and the streamer
/// on the second. The streamer's namespace is a prefix of the translated one,
/// so each relay's SUBSCRIBE also goes to the other relay.
pub(crate) async fn run(
    config: &ClientConfig,
    relay_urls: [&str; 2],
    broadcast_namespace: &str,
) -> Result<()> {
    let namespace = format!("{broadcast_namespace}/translated");
    let first = Viewer::connect(config, relay_urls[0], &namespace).await?;
    let second = Viewer::connect(config, relay_urls[1], &namespace).await?;
    for viewer in [&first, &second] {
        let catalog = tokio::time::timeout(
            STEP_TIMEOUT,
            read_catalog_with_retry(&viewer.session, &namespace),
        )
        .await
        .context("translated catalog did not arrive")??;
        ensure!(
            !lists_source_text(&catalog),
            "text_ja is not listed while nothing is translated"
        );
    }

    let (first_audio, second_audio) =
        tokio::try_join!(first.subscribe("audio_en"), second.subscribe("audio_en"))?;
    tokio::try_join!(
        first.wait_for_source_text(true),
        second.wait_for_source_text(true)
    )?;
    let (mut first_text, mut second_text) = tokio::try_join!(
        first.subscribe(SOURCE_TEXT_TRACK),
        second.subscribe(SOURCE_TEXT_TRACK)
    )?;
    tokio::try_join!(first_text.next_text(), second_text.next_text())?;
    tracing::info!("viewers on both relays get the source transcript");

    let korean = first.subscribe("audio_ko").await?;
    first.unsubscribe(first_audio).await?;
    second.unsubscribe(second_audio).await?;
    for _ in 0..TEXTS_PAST_THE_FIRST_LANGUAGE {
        tokio::try_join!(first_text.next_text(), second_text.next_text())?;
    }
    tracing::info!("another language takes the source transcript over");

    first.unsubscribe(korean).await?;
    tokio::try_join!(first_text.ended(), second_text.ended())?;
    tokio::try_join!(
        first.wait_for_source_text(false),
        second.wait_for_source_text(false)
    )?;
    tracing::info!("the source transcript ends and leaves the catalog with the translation");
    Ok(())
}

fn lists_source_text(catalog: &Catalog) -> bool {
    let tracks = catalog.tracks.as_slice();
    tracks.iter().any(|track| track.name == SOURCE_TEXT_TRACK)
}

struct Viewer {
    _endpoint: Endpoint<QUIC>,
    session: Session,
    namespace: TrackNamespace,
}

struct SubscribedTrack {
    subscription: Subscription,
    reader: TrackReader,
}

impl Viewer {
    async fn connect(config: &ClientConfig, relay_url: &str, namespace: &str) -> Result<Self> {
        let endpoint = Endpoint::<QUIC>::create_client(config)?;
        let session = endpoint.connect(relay_url).await?.await?;
        Ok(Self {
            _endpoint: endpoint,
            session,
            namespace: TrackNamespace::from_fields(namespace.split('/')),
        })
    }

    async fn subscribe(&self, track_name: &str) -> Result<SubscribedTrack> {
        let mut subscriber = self.session.subscriber();
        let subscription = tokio::time::timeout(
            ANSWER_TIMEOUT,
            subscriber.subscribe(
                self.namespace.clone(),
                TrackName::from(track_name),
                SubscribeOption::default(),
            ),
        )
        .await
        .with_context(|| format!("the SUBSCRIBE of {track_name} was not answered in time"))??;
        let reader = subscriber.track_reader(&subscription);
        Ok(SubscribedTrack {
            subscription,
            reader,
        })
    }

    async fn unsubscribe(&self, track: SubscribedTrack) -> Result<()> {
        self.session
            .subscriber()
            .unsubscribe(&track.subscription)
            .await?;
        Ok(())
    }

    async fn wait_for_source_text(&self, listed: bool) -> Result<()> {
        let mut catalogs = self.subscribe(CATALOG_TRACK_NAME).await?;
        tokio::time::timeout(STEP_TIMEOUT, async {
            loop {
                let object = catalogs
                    .reader
                    .next_object()
                    .await?
                    .context("the catalog track ended")?;
                let catalog: Catalog = serde_json::from_slice(&object.payload)?;
                if lists_source_text(&catalog) == listed {
                    return anyhow::Ok(());
                }
            }
        })
        .await
        .with_context(|| format!("no catalog with text_ja listed: {listed}"))??;
        self.unsubscribe(catalogs).await
    }
}

impl SubscribedTrack {
    async fn next_text(&mut self) -> Result<()> {
        tokio::time::timeout(STEP_TIMEOUT, self.reader.next_object())
            .await
            .context("no text arrived")??
            .context("the track ended without a text")?;
        Ok(())
    }

    async fn ended(&mut self) -> Result<()> {
        tokio::time::timeout(STEP_TIMEOUT, async {
            while self.reader.next_object().await?.is_some() {}
            anyhow::Ok(())
        })
        .await
        .context("text_ja did not end with the translation")?
    }
}
