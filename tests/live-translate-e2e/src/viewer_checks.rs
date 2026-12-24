use std::time::Duration;

use anyhow::{Context, Result, ensure};
use mediapack::loc::{LocObject, from_extension_headers};
use moqt::{
    ClientConfig, Endpoint, QUIC, Session, TrackName, TrackNamespace, subscribe::SubscribeOption,
};
use msf::{CATALOG_TRACK_NAME, Catalog};

use crate::{source_streamer::SOURCE_AUDIO_TRACK, unix_micros};

const TRANSLATED_OBJECTS_TO_CHECK: usize = 100;
const ECHO_DELAY_MICROS: i64 = 3_700_000;
const DELAY_TOLERANCE_MICROS: i64 = 400_000;
const FRAME_MICROS: u64 = 20_000;
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn run(
    config: &ClientConfig,
    relay_url: &str,
    broadcast_namespace: &str,
) -> Result<()> {
    let endpoint = Endpoint::<QUIC>::create_client(config)?;
    let session = endpoint.connect(relay_url).await?.await?;
    let translated_namespace = format!("{broadcast_namespace}/translated");
    let catalog = tokio::time::timeout(
        STEP_TIMEOUT,
        read_catalog_with_retry(&session, &translated_namespace),
    )
    .await
    .context("translated catalog did not arrive")??;
    check_catalog(&catalog, broadcast_namespace)?;
    check_unknown_language_is_rejected(&session, &translated_namespace).await?;
    tokio::time::timeout(
        STEP_TIMEOUT,
        check_translated_timestamps(&session, &translated_namespace),
    )
    .await
    .context("translated audio did not arrive")??;
    Ok(())
}

pub(crate) async fn read_catalog_with_retry(session: &Session, namespace: &str) -> Result<Catalog> {
    loop {
        match first_catalog_object(session, namespace).await {
            Ok(object) => {
                return serde_json::from_slice(&object.payload).context("parse translated catalog");
            }
            Err(error) => {
                tracing::info!(?error, "translated catalog not ready yet");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn first_catalog_object(session: &Session, namespace: &str) -> Result<moqt::TrackObject> {
    let mut subscriber = session.subscriber();
    let (subscription, mut reader) = subscriber
        .subscribe_current_group(
            TrackNamespace::from_fields(namespace.split('/')),
            TrackName::from(CATALOG_TRACK_NAME),
            SubscribeOption::default(),
        )
        .await?;
    let object = reader
        .next_object()
        .await?
        .context("track ended without an object")?;
    let _ = subscriber.unsubscribe(&subscription).await;
    Ok(object)
}

fn check_catalog(catalog: &Catalog, broadcast_namespace: &str) -> Result<()> {
    let tracks = catalog.tracks.as_slice();
    let find = |name: &str| tracks.iter().find(|track| track.name == name);
    let video = find("video").context("catalog lists the source video")?;
    ensure!(
        video.namespace.as_deref() == Some(broadcast_namespace),
        "video points at the broadcast"
    );
    let source = find(SOURCE_AUDIO_TRACK).context("catalog lists the source audio")?;
    ensure!(
        source.lang.as_deref() == Some("ja"),
        "source audio is Japanese"
    );
    let english = find("audio_en").context("catalog lists English")?;
    ensure!(
        english.namespace.is_none(),
        "translated tracks live in the catalog's namespace"
    );
    ensure!(
        english.alt_group == source.alt_group,
        "languages share one alt group"
    );
    tracing::info!(tracks = tracks.len(), "translated catalog is correct");
    Ok(())
}

async fn check_unknown_language_is_rejected(session: &Session, namespace: &str) -> Result<()> {
    let result = session
        .subscriber()
        .subscribe(
            TrackNamespace::from_fields(namespace.split('/')),
            TrackName::from("audio_fr"),
            SubscribeOption::default(),
        )
        .await;
    ensure!(
        result.is_err(),
        "a language outside the list must be rejected"
    );
    tracing::info!("unknown language is rejected");
    Ok(())
}

struct ReceivedAudio {
    group_id: u64,
    object_id: u64,
    timestamp: u64,
    received_micros: i64,
}

fn check_ordered_timestamps(mut objects: Vec<ReceivedAudio>) -> Result<Vec<ReceivedAudio>> {
    objects.sort_unstable_by_key(|object| (object.group_id, object.object_id));
    for pair in objects.windows(2) {
        ensure!(
            pair[1].timestamp >= pair[0].timestamp + FRAME_MICROS,
            "timestamps advance by at least one frame"
        );
    }
    Ok(objects)
}

async fn check_translated_timestamps(session: &Session, namespace: &str) -> Result<()> {
    let mut subscriber = session.subscriber();
    let subscription = subscriber
        .subscribe(
            TrackNamespace::from_fields(namespace.split('/')),
            TrackName::from("audio_en"),
            SubscribeOption::default(),
        )
        .await?;
    let mut reader = subscriber.track_reader(&subscription);
    let mut objects = Vec::with_capacity(TRANSLATED_OBJECTS_TO_CHECK);
    while objects.len() < TRANSLATED_OBJECTS_TO_CHECK {
        let object = reader
            .next_object()
            .await?
            .context("translated audio ended")?;
        let received_micros = unix_micros();
        let loc = LocObject {
            extensions: from_extension_headers(&object.extension_headers),
            payload: object.payload,
        };
        let timestamp = loc
            .capture_timestamp()
            .context("translated object has a timestamp")?
            .micros();
        objects.push(ReceivedAudio {
            group_id: object.group_id,
            object_id: object.object_id,
            timestamp,
            received_micros: received_micros as i64,
        });
    }
    let _ = subscriber.unsubscribe(&subscription).await;
    let objects = check_ordered_timestamps(objects)?;
    let mut delays: Vec<i64> = objects
        .iter()
        .map(|object| object.received_micros - object.timestamp as i64)
        .collect();
    delays.sort_unstable();
    let median = delays[delays.len() / 2];
    tracing::info!(
        median_micros = median,
        "translated audio arrives this long after its timestamp"
    );
    ensure!(
        (median - ECHO_DELAY_MICROS).abs() <= DELAY_TOLERANCE_MICROS,
        "translated timestamps sit at the source time: median arrival lag {median} µs, expected about {ECHO_DELAY_MICROS} µs"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_interleaved_groups_by_location() {
        // Arrange: objects from two groups arrive interleaved and out of order inside each group.
        let objects = vec![
            ReceivedAudio {
                group_id: 2,
                object_id: 0,
                timestamp: 4 * FRAME_MICROS,
                received_micros: 0,
            },
            ReceivedAudio {
                group_id: 1,
                object_id: 2,
                timestamp: 3 * FRAME_MICROS,
                received_micros: 0,
            },
            ReceivedAudio {
                group_id: 2,
                object_id: 1,
                timestamp: 5 * FRAME_MICROS,
                received_micros: 0,
            },
            ReceivedAudio {
                group_id: 1,
                object_id: 0,
                timestamp: FRAME_MICROS,
                received_micros: 0,
            },
            ReceivedAudio {
                group_id: 1,
                object_id: 1,
                timestamp: 2 * FRAME_MICROS,
                received_micros: 0,
            },
        ];

        // Act
        let ordered = check_ordered_timestamps(objects).expect("timestamps are in order");

        // Assert: groups are sorted and objects keep their order inside each group.
        let locations: Vec<(u64, u64)> = ordered
            .iter()
            .map(|object| (object.group_id, object.object_id))
            .collect();
        assert_eq!(locations, vec![(1, 0), (1, 1), (1, 2), (2, 0), (2, 1)]);
    }
}
