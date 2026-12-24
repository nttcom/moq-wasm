use anyhow::Context;
use e2e_client::relay_url;
use moqt::{
    CertificateVerification, ClientConfig, Version,
    client::{PublishTrackOptions, Session, SubscribeOptions},
    object::{ExtensionHeaders, Location},
};

use crate::unique_namespace;

async fn connect(version: Version) -> anyhow::Result<Session> {
    Ok(Session::connect(
        &relay_url(),
        &ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            versions: vec![version],
            ..ClientConfig::default()
        },
    )
    .await?)
}

/// The relay caches datagram objects but no FETCH coverage for them, so a
/// FETCH of a datagram track goes upstream to the publisher. The fetched copy
/// must carry the same forwarding preference as the live datagram (on
/// draft-14, its Subgroup ID is its Object ID).
pub(crate) async fn run_datagram_track_fetch(version: Version) -> anyhow::Result<()> {
    // Arrange: a live subscriber has both objects, so the relay caches them.
    // Object ID 1 differs from Subgroup ID 0 on draft-14.
    let namespace = unique_namespace("datagram-fetch");
    let namespace: Vec<&str> = namespace.split('/').collect();
    let track_name = "cursor";
    let publisher = connect(version).await?;
    let writer = publisher
        .publish_track(
            &namespace,
            track_name,
            PublishTrackOptions {
                datagram: true,
                ..PublishTrackOptions::default()
            },
        )
        .await?;
    let _announcement = publisher.announce(&namespace).await?;
    let subscriber = connect(version).await?;
    let live = subscriber
        .subscribe(&namespace, track_name, SubscribeOptions::default())
        .await?;
    anyhow::ensure!(
        writer.next_subscriber().await,
        "the publisher never saw the subscription"
    );
    let mut sent = Vec::new();
    for (object_id, payload) in [(0, b"a"), (1, b"b")] {
        let group_id = writer
            .write(
                payload.as_slice().into(),
                object_id == 0,
                ExtensionHeaders::default(),
            )
            .await?
            .context("no subscriber took the object")?;
        let object = live.next().await?.context("the subscription ended")?;
        assert_eq!((object.group_id, object.object_id), (group_id, object_id));
        sent.push((group_id, object_id, payload.to_vec()));
    }
    let group_id = sent[0].0;

    // Act
    let fetcher = connect(version).await?;
    let fetch = fetcher
        .fetch(
            &namespace,
            track_name,
            Location {
                group_id,
                object_id: 0,
            },
            Location {
                group_id,
                object_id: 2,
            },
        )
        .await?;
    let mut fetched = Vec::new();
    while let Some(object) = fetch.next().await? {
        fetched.push((object.group_id, object.object_id, object.payload.to_vec()));
    }

    // Assert: the FETCH returns both objects, and a session that subscribes
    // later receives the next one.
    assert_eq!(fetched, sent);
    let later = connect(version).await?;
    let later = later
        .subscribe(&namespace, track_name, SubscribeOptions::default())
        .await?;
    writer
        .write(b"c".as_slice().into(), true, ExtensionHeaders::default())
        .await?;
    let object = later.next().await?.context("the subscription ended")?;
    assert_eq!(object.payload.to_vec(), b"c");

    tracing::info!(?version, "[datagram-fetch] OK");
    Ok(())
}
