use std::{
    future::Future,
    net::{SocketAddr, ToSocketAddrs},
    str::FromStr,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, Session, SessionEvent, Subscription,
    TerminationErrorCode, TrackName, TrackNamespace, TrackProperties, Version,
    fetch::{Fetch, FetchOption},
    namespace::NamespaceInterest,
    object::{
        ContentExists, ExtensionHeaders, ForwardingPreference, KeyValuePair, Location, Object,
        ObjectStatus, Subgroup, SubgroupStart, TrackData, VariantType,
    },
    publish::PublishOption,
    subscribe::SubscribeOption,
};
use redis::AsyncCommands;

const DEFAULT_RELAY_A_URL: &str = "moqt://localhost:4433";
const DEFAULT_RELAY_B_URL: &str = "moqt://localhost:4434";
const DEFAULT_REDIS_URL: &str = "redis://localhost:6379";
const DEFAULT_TRACK_NAMESPACE: &str = "anon/App/Channel/UserA";
const DEFAULT_TRACK_NAME: &str = "video";
const TEST_PAYLOAD: &[u8] = b"cascading relay e2e payload";
const CATALOG_TRACK_NAME: &str = "catalog";
const CATALOG_PAYLOAD: &[u8] = b"cascading relay e2e catalog payload";
const ORDERED_OBJECT_COUNT: usize = 50;

/// The drafts every client offers, from `--moqt-versions`.
static CLIENT_VERSIONS: OnceLock<Vec<Version>> = OnceLock::new();

#[derive(Debug)]
struct Config {
    relay_a_url: String,
    relay_b_url: String,
    redis_url: String,
    track_namespace: String,
    track_name: String,
    /// The drafts the clients offer, most preferred first.
    versions: Vec<Version>,
}

struct PubSubResult {
    _publisher_session: Arc<Session>,
    _subscriber_session: Arc<Session>,
    subscriber_event_task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

#[derive(Clone, Copy, Debug)]
enum PublisherSetup {
    PublishNamespaceOnly,
    PublishNamespaceAndTrack,
    TrackOnly,
}

impl Drop for PubSubResult {
    fn drop(&mut self) {
        if let Some(task) = &self.subscriber_event_task {
            task.abort();
        }
    }
}

impl Config {
    fn from_args() -> anyhow::Result<Self> {
        let mut config = Self {
            relay_a_url: DEFAULT_RELAY_A_URL.to_string(),
            relay_b_url: DEFAULT_RELAY_B_URL.to_string(),
            redis_url: DEFAULT_REDIS_URL.to_string(),
            track_namespace: DEFAULT_TRACK_NAMESPACE.to_string(),
            track_name: DEFAULT_TRACK_NAME.to_string(),
            versions: moqt::DEFAULT_VERSIONS.to_vec(),
        };

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing value for {arg}"))?;
            match arg.as_str() {
                "--relay-a-url" | "--publisher-url" => config.relay_a_url = value,
                "--relay-b-url" | "--subscriber-url" => config.relay_b_url = value,
                "--redis-url" => config.redis_url = value,
                "--track-namespace" => config.track_namespace = value,
                "--track-name" => config.track_name = value,
                "--moqt-versions" => config.versions = moqt_versions(&value)?,
                _ => bail!("unknown argument: {arg}"),
            }
        }

        Ok(config)
    }

    fn validate_distinct_relays(&self) -> anyhow::Result<()> {
        let relay_a_address = relay_socket_addr(&self.relay_a_url)?;
        let relay_b_address = relay_socket_addr(&self.relay_b_url)?;
        if relay_a_address == relay_b_address {
            bail!(
                "relay-a and relay-b must use different endpoints: {}",
                relay_a_address
            );
        }

        tracing::info!(
            %relay_a_address,
            %relay_b_address,
            "validated relay endpoints are different"
        );
        Ok(())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,cascading_relay_e2e=info"));
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    let config = Config::from_args()?;
    config.validate_distinct_relays()?;
    CLIENT_VERSIONS
        .set(config.versions.clone())
        .expect("main sets the client drafts once");
    tracing::info!(?config, "starting cascading relay e2e");

    tokio::time::timeout(Duration::from_secs(90), run(config))
        .await
        .context("timed out running cascading relay e2e")?
}

async fn run(config: Config) -> anyhow::Result<()> {
    let run_id = run_id();

    run_pub_sub_scenario(
        "single relay pub/sub",
        &config.relay_a_url,
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, &run_id, "single"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "dual-a-to-b"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub relay-b to relay-a",
        &config.relay_b_url,
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, &run_id, "dual-b-to-a"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub caused by end subscriber subscribe",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "subscribe-caused"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceOnly,
    )
    .await?;

    run_publish_only_scenario(
        &config.redis_url,
        "relay-a",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "publish-only-a-to-b"),
        &config.track_name,
    )
    .await?;

    run_namespace_catalog_track_scenario(
        "dual relay namespace -> catalog -> track relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "catalog-track-a-to-b"),
        &config.track_name,
    )
    .await?;

    run_ordered_objects_scenario(
        "dual relay ordered objects relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "ordered-a-to-b"),
        &config.track_name,
        ORDERED_OBJECT_COUNT,
    )
    .await?;

    run_joined_subscribe_joining_fetch_scenario(
        "dual relay joining fetch on a joined upstream relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "joined-joining-fetch"),
        &config.track_name,
    )
    .await?;

    if config.versions.contains(&Version::Draft18) {
        run_track_properties_scenario(
            "dual relay draft-18 track properties relay-a to relay-b",
            &config.relay_a_url,
            &config.relay_b_url,
            &scenario_namespace(&config.track_namespace, &run_id, "track-properties"),
            &config.track_name,
        )
        .await?;

        run_rendezvous_scenario(
            "dual relay rendezvous: publisher on relay-a after a held SUBSCRIBE on relay-b",
            &config.relay_a_url,
            &config.relay_b_url,
            &scenario_namespace(&config.track_namespace, &run_id, "rendezvous"),
            &config.track_name,
        )
        .await?;
    }

    run_prefix_scenario(
        "dual relay prefix matching: track below a namespace published on relay-a",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "prefix"),
        &config.track_name,
    )
    .await?;

    run_namespace_cleanup_scenario(
        &config.redis_url,
        "relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "cleanup"),
        &config.track_name,
    )
    .await?;

    run_publisher_leave_scenario(
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, &run_id, "publisher-leave"),
    )
    .await?;

    run_lost_route_restore_scenario(
        &config.redis_url,
        "relay-a",
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, &run_id, "route-restore"),
    )
    .await?;

    tracing::info!("cascading relay e2e passed");
    println!("cascading relay e2e passed");
    Ok(())
}

/// `draft-18,draft-14` style, most preferred first.
fn moqt_versions(text: &str) -> anyhow::Result<Vec<Version>> {
    text.split(',')
        .map(|name| match name.trim() {
            "draft-14" => Ok(Version::Draft14),
            "draft-18" => Ok(Version::Draft18),
            other => bail!("--moqt-versions lists draft-14 and draft-18 only, got {other:?}"),
        })
        .collect()
}

/// Track Properties the relays understand none of, an even and an odd one.
fn unknown_track_properties() -> TrackProperties {
    TrackProperties::from_pairs(vec![
        KeyValuePair {
            key: 0x0B,
            value: VariantType::Odd(Bytes::from_static(&[0x38, 0x80, 0x05])),
        },
        KeyValuePair {
            key: 0x38,
            value: VariantType::Even(7),
        },
    ])
}

/// A SUBSCRIBE on relay-b for a track below a namespace published on
/// relay-a reaches that publisher (Namespace Prefix Matching, draft-18 §9.5,
/// draft-14 §8.4).
async fn run_prefix_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(scenario = name, %track_namespace, "running prefix scenario");
    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    publisher_session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let publisher_task = spawn_publisher_event_loop(publisher_session.clone(), TEST_PAYLOAD);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = connect_with_retry(subscriber_url).await?;
    let mut subscriber = subscriber_session.subscriber();
    tokio::time::timeout(
        Duration::from_secs(15),
        subscriber.subscribe(
            TrackNamespace::from_fields(format!("{track_namespace}/member").split('/')),
            TrackName::from(track_name),
            SubscribeOption::default(),
        ),
    )
    .await
    .context("timed out waiting for SUBSCRIBE_OK")?
    .context("the SUBSCRIBE below the published namespace was not accepted")?;
    publisher_task.abort();
    tracing::info!(scenario = name, "prefix scenario passed");
    Ok(())
}

/// A SUBSCRIBE held on relay-b by its RENDEZVOUS_TIMEOUT (draft-18 §10.2.6)
/// is accepted once a publisher of the namespace appears on relay-a: the hold
/// makes relay-b watch the namespace, so relay-a announces it there.
async fn run_rendezvous_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(scenario = name, %track_namespace, "running rendezvous scenario");
    let subscriber_session = connect_with_retry(subscriber_url).await?;
    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    let publisher_task = spawn_publisher_event_loop(publisher_session.clone(), TEST_PAYLOAD);
    let mut subscriber = subscriber_session.subscriber();
    let subscribed = subscriber.subscribe(
        TrackNamespace::from_fields(track_namespace.split('/')),
        TrackName::from(track_name),
        SubscribeOption {
            rendezvous_timeout: Some(8_000),
            ..SubscribeOption::default()
        },
    );
    let published = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        publisher_session
            .publisher()
            .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
            .await
    };
    let (subscribed, published) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(subscribed, published)
    })
    .await
    .context("timed out waiting for the held SUBSCRIBE")?;
    published.context("publisher failed to publish namespace")?;
    subscribed.context("the held SUBSCRIBE was not accepted")?;
    publisher_task.abort();
    tracing::info!(scenario = name, "rendezvous scenario passed");
    Ok(())
}

/// A draft-18 track published on relay-a reaches a subscriber of relay-b
/// with the Track Properties of its PUBLISH, unchanged (draft-18 §2.5): the
/// relays cascade in draft-18 when both accept it.
async fn run_track_properties_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(scenario = name, %track_namespace, "running track properties scenario");
    let publisher_session = connect_with_retry(publisher_url).await?;
    let publisher = publisher_session.publisher();
    publisher
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let _published = publisher
        .publish(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            PublishOption {
                track_properties: unknown_track_properties(),
                ..PublishOption::default()
            },
        )
        .await
        .context("publisher failed to publish track")?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = connect_with_retry(subscriber_url).await?;
    let subscription = tokio::time::timeout(
        Duration::from_secs(15),
        subscriber_session.subscriber().subscribe(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            SubscribeOption::default(),
        ),
    )
    .await
    .context("timed out waiting for SUBSCRIBE_OK")?
    .context("subscriber failed to subscribe")?;

    if subscription.track_properties() != &unknown_track_properties() {
        bail!(
            "{name}: the subscriber got {:?}, not the published track properties",
            subscription.track_properties()
        );
    }
    tracing::info!(scenario = name, "track properties scenario passed");
    Ok(())
}

async fn run_namespace_cleanup_scenario(
    redis_url: &str,
    subscriber_relay_id: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(
        %track_namespace,
        %track_name,
        "running dual relay namespace cleanup scenario"
    );
    delete_redis_keys(redis_url, &[namespace_subscription_key(track_namespace)]).await?;

    let result = run_pub_sub_scenario(
        "dual relay pub/sub with subscribe namespace",
        publisher_url,
        subscriber_url,
        track_namespace,
        track_name,
        Some(track_namespace),
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    wait_for_hash_field(
        redis_url,
        &namespace_subscription_key(track_namespace),
        subscriber_relay_id,
        Some("active"),
        Duration::from_secs(5),
    )
    .await
    .context("subscriber relay did not register SUBSCRIBE_NAMESPACE route")?;

    tracing::info!(
        relay_id = subscriber_relay_id,
        track_namespace_prefix = %track_namespace,
        "dropping subscriber session and waiting for namespace subscription cleanup"
    );
    drop(result);

    wait_for_hash_field(
        redis_url,
        &namespace_subscription_key(track_namespace),
        subscriber_relay_id,
        None,
        Duration::from_secs(15),
    )
    .await
    .context("subscriber relay did not remove SUBSCRIBE_NAMESPACE route after session close")?;
    Ok(())
}

/// A subscriber on relay-b that joins after a publisher on relay-a announced
/// its namespace is told when the publisher leaves, though relay-b learned the
/// namespace from the route registry, not from relay-a.
async fn run_publisher_leave_scenario(
    publisher_url: &str,
    subscriber_url: &str,
    room: &str,
) -> anyhow::Result<()> {
    let track_namespace = format!("{room}/alice");
    tracing::info!(%track_namespace, "running publisher leave scenario");
    let publisher_session = connect_with_retry(publisher_url).await?;
    publisher_session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = connect_with_retry(subscriber_url).await?;
    subscriber_session
        .subscriber()
        .subscribe_namespace(
            TrackNamespace::from_fields(room.split('/')),
            NamespaceInterest::Namespaces,
        )
        .await
        .context("subscriber failed to subscribe namespace")?;
    tokio::time::timeout(
        Duration::from_secs(10),
        next_namespace_event(&subscriber_session, &track_namespace, true),
    )
    .await
    .context("subscriber was not told of the published namespace")??;

    publisher_session.close_with_error(TerminationErrorCode::NoError, "leaving");
    tokio::time::timeout(
        Duration::from_secs(10),
        next_namespace_event(&subscriber_session, &track_namespace, false),
    )
    .await
    .context("subscriber was not told that the publisher left")??;
    tracing::info!("publisher leave scenario passed");
    Ok(())
}

/// Waits for the PUBLISH_NAMESPACE of `track_namespace` when `published`, else
/// its PUBLISH_NAMESPACE_DONE; answers every PUBLISH_NAMESPACE it reads.
async fn next_namespace_event(
    session: &Session,
    track_namespace: &str,
    published: bool,
) -> anyhow::Result<()> {
    let track_namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    loop {
        match session.receive_event().await? {
            SessionEvent::PublishNamespace(handler) => {
                handler.ok().await?;
                if published && handler.track_namespace == track_namespace {
                    return Ok(());
                }
            }
            SessionEvent::PublishNamespaceDone(handler) => {
                if !published && handler.track_namespace == track_namespace {
                    return Ok(());
                }
            }
            SessionEvent::ProtocolViolation() => bail!("subscriber protocol violation"),
            SessionEvent::Disconnected() => bail!("subscriber disconnected"),
            _ => {}
        }
    }
}

/// A track published with PUBLISH alone is found from the other relay through
/// a track route, removed when the publisher leaves; PUBLISH registers no
/// namespace route.
async fn run_publish_only_scenario(
    redis_url: &str,
    publisher_relay_id: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    let route_key = track_publisher_key(track_namespace, track_name);
    let result = run_pub_sub_scenario(
        "dual relay pub/sub publish only relay-a to relay-b",
        publisher_url,
        subscriber_url,
        track_namespace,
        track_name,
        None,
        PublisherSetup::TrackOnly,
    )
    .await?;

    wait_for_hash_field(
        redis_url,
        &route_key,
        publisher_relay_id,
        Some("active"),
        Duration::from_secs(5),
    )
    .await
    .context("publisher relay did not register PUBLISH route")?;
    if let Some(status) = hash_field(
        redis_url,
        &namespace_publisher_key(track_namespace),
        publisher_relay_id,
    )
    .await?
    {
        bail!("PUBLISH registered a namespace route ({status})");
    }

    tracing::info!(
        relay_id = publisher_relay_id,
        %route_key,
        "dropping publisher session and waiting for PUBLISH route cleanup"
    );
    drop(result);

    wait_for_hash_field(
        redis_url,
        &route_key,
        publisher_relay_id,
        None,
        Duration::from_secs(15),
    )
    .await
    .context("publisher relay did not remove PUBLISH route after session close")?;
    Ok(())
}

async fn run_lost_route_restore_scenario(
    redis_url: &str,
    publisher_relay_id: &str,
    publisher_url: &str,
    track_namespace: &str,
) -> anyhow::Result<()> {
    tracing::info!(%track_namespace, "running lost route restore scenario");
    let route_key = namespace_publisher_key(track_namespace);
    let publisher_session = connect_with_retry(publisher_url).await?;
    publisher_session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    wait_for_hash_field(
        redis_url,
        &route_key,
        publisher_relay_id,
        Some("active"),
        Duration::from_secs(5),
    )
    .await
    .context("publisher relay did not register PUBLISH_NAMESPACE route")?;

    tracing::info!(
        relay_id = publisher_relay_id,
        %route_key,
        "deleting relay entry and route as if their TTLs had lapsed"
    );
    delete_redis_keys(
        redis_url,
        &[relay_key(publisher_relay_id), route_key.clone()],
    )
    .await?;

    wait_for_hash_field(
        redis_url,
        &relay_key(publisher_relay_id),
        "status",
        Some("active"),
        Duration::from_secs(10),
    )
    .await
    .context("publisher relay did not restore its relay entry")?;
    wait_for_hash_field(
        redis_url,
        &route_key,
        publisher_relay_id,
        Some("active"),
        Duration::from_secs(10),
    )
    .await
    .context("publisher relay did not restore its PUBLISH_NAMESPACE route")?;
    Ok(())
}

async fn run_pub_sub_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
    subscribe_namespace_prefix: Option<&str>,
    publisher_setup: PublisherSetup,
) -> anyhow::Result<PubSubResult> {
    tracing::info!(
        scenario = name,
        %publisher_url,
        %subscriber_url,
        %track_namespace,
        %track_name,
        ?publisher_setup,
        "running pub/sub scenario"
    );

    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    let publisher = publisher_session.publisher();
    if !matches!(publisher_setup, PublisherSetup::TrackOnly) {
        publisher
            .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
            .await
            .context("publisher failed to publish namespace")?;
    }
    let published_resource = if !matches!(publisher_setup, PublisherSetup::PublishNamespaceOnly) {
        let subscription = publisher
            .publish(
                TrackNamespace::from_fields(track_namespace.split('/')),
                TrackName::from(track_name),
                moqt::publish::PublishOption::default(),
            )
            .await
            .context("publisher failed to publish track")?;
        Some(subscription)
    } else {
        None
    };

    let publisher_task = if published_resource.is_some() {
        None
    } else {
        Some(spawn_publisher_event_loop(
            publisher_session.clone(),
            TEST_PAYLOAD,
        ))
    };

    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = Arc::new(connect_with_retry(subscriber_url).await?);
    let subscriber_event_task = if subscribe_namespace_prefix.is_some() {
        Some(spawn_subscriber_namespace_event_loop(
            subscriber_session.clone(),
        ))
    } else {
        None
    };

    if let Some(prefix) = subscribe_namespace_prefix {
        tracing::info!(track_namespace_prefix = %prefix, "subscriber sending SUBSCRIBE_NAMESPACE");
        subscriber_session
            .subscriber()
            .subscribe_namespace(
                TrackNamespace::from_fields(prefix.split('/')),
                NamespaceInterest::NamespacesAndTracks,
            )
            .await
            .context("subscriber failed to subscribe namespace")?;
    }

    let received = if let Some(published_resource) = published_resource {
        let publisher_session = publisher_session.clone();
        subscribe_and_receive_one_object_after_subscribe(
            subscriber_session.clone(),
            track_namespace.to_string(),
            track_name.to_string(),
            move || send_test_object(publisher_session, published_resource, TEST_PAYLOAD),
        )
        .await?
    } else {
        subscribe_and_receive_one_object(
            subscriber_session.clone(),
            track_namespace.to_string(),
            track_name.to_string(),
        )
        .await?
    };

    if let Some(publisher_task) = publisher_task {
        publisher_task.await??;
    }
    if received != TEST_PAYLOAD {
        bail!(
            "unexpected payload in {name}: expected {:?}, got {:?}",
            TEST_PAYLOAD,
            received
        );
    }

    tracing::info!(scenario = name, "pub/sub scenario passed");
    Ok(PubSubResult {
        _publisher_session: publisher_session,
        _subscriber_session: subscriber_session,
        subscriber_event_task,
    })
}

/// Exercises the realistic call flow end to end across two relays:
/// publisher PUBLISH_NAMESPACE on relay-a, subscriber SUBSCRIBE_NAMESPACE on
/// relay-b (and observes the resulting PUBLISH_NAMESPACE), then SUBSCRIBE the
/// `catalog` track and a media track, verifying the right object arrives on each.
async fn run_namespace_catalog_track_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    media_track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(
        scenario = name,
        %publisher_url,
        %subscriber_url,
        %track_namespace,
        catalog_track_name = CATALOG_TRACK_NAME,
        %media_track_name,
        "running namespace -> catalog -> track scenario"
    );

    // Publisher: announce the namespace and answer SUBSCRIBE for catalog + media.
    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    publisher_session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let publisher_task =
        spawn_catalog_track_publisher_loop(publisher_session.clone(), media_track_name.to_string());

    // Give the namespace route time to propagate to the subscriber relay.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Subscriber: SUBSCRIBE_NAMESPACE and wait for the matching PUBLISH_NAMESPACE.
    let subscriber_session = Arc::new(connect_with_retry(subscriber_url).await?);
    let (discovered_tx, mut discovered_rx) =
        tokio::sync::mpsc::unbounded_channel::<TrackNamespace>();
    let subscriber_task =
        spawn_subscriber_namespace_discovery_loop(subscriber_session.clone(), discovered_tx);

    tracing::info!(track_namespace_prefix = %track_namespace, "subscriber sending SUBSCRIBE_NAMESPACE");
    subscriber_session
        .subscriber()
        .subscribe_namespace(
            TrackNamespace::from_fields(track_namespace.split('/')),
            NamespaceInterest::NamespacesAndTracks,
        )
        .await
        .context("subscriber failed to subscribe namespace")?;

    let discovered = tokio::time::timeout(Duration::from_secs(15), discovered_rx.recv())
        .await
        .context("timed out waiting for PUBLISH_NAMESPACE")?
        .context("subscriber namespace discovery loop closed before PUBLISH_NAMESPACE")?;
    if !discovered.starts_with(&TrackNamespace::from_fields(track_namespace.split('/'))) {
        bail!(
            "discovered namespace {discovered:?} does not match expected prefix {track_namespace:?}"
        );
    }
    tracing::info!(%discovered, "subscriber discovered namespace via PUBLISH_NAMESPACE");

    // SUBSCRIBE the catalog track and verify its object.
    let catalog = subscribe_and_receive_one_object(
        subscriber_session.clone(),
        track_namespace.to_string(),
        CATALOG_TRACK_NAME.to_string(),
    )
    .await
    .context("subscriber failed to receive catalog object")?;
    if catalog != CATALOG_PAYLOAD {
        bail!(
            "unexpected catalog payload in {name}: expected {:?}, got {:?}",
            CATALOG_PAYLOAD,
            catalog
        );
    }
    tracing::info!("subscriber received expected catalog object");

    // SUBSCRIBE the media track and verify its object.
    let media = subscribe_and_receive_one_object(
        subscriber_session.clone(),
        track_namespace.to_string(),
        media_track_name.to_string(),
    )
    .await
    .context("subscriber failed to receive track object")?;
    if media != TEST_PAYLOAD {
        bail!(
            "unexpected track payload in {name}: expected {:?}, got {:?}",
            TEST_PAYLOAD,
            media
        );
    }
    tracing::info!("subscriber received expected track object");

    publisher_task.abort();
    subscriber_task.abort();
    tracing::info!(
        scenario = name,
        "namespace -> catalog -> track scenario passed"
    );
    Ok(())
}

/// Publisher event loop that answers SUBSCRIBE for the catalog and media tracks,
/// sending a distinct payload on each so the subscriber can tell them apart.
fn spawn_catalog_track_publisher_loop(
    session: Arc<Session>,
    media_track_name: String,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            let event = session.receive_event().await?;
            match event {
                SessionEvent::Subscribe(handler) => {
                    let track_name = handler.track_name.clone();
                    let payload: &'static [u8] = if track_name == CATALOG_TRACK_NAME {
                        CATALOG_PAYLOAD
                    } else if track_name == *media_track_name {
                        TEST_PAYLOAD
                    } else {
                        tracing::warn!(%track_name, "publisher ignoring subscribe for unexpected track");
                        continue;
                    };
                    tracing::info!(
                        track_namespace = %handler.track_namespace,
                        %track_name,
                        "publisher received subscribe; responding with object"
                    );
                    // `ok()` allocates and returns the track_alias for this track;
                    // send objects on that same alias so the relay can route them.
                    // Hardcoding 0 collides once a second track is subscribed.
                    let track_alias = handler.ok(1_000_000, ContentExists::False).await?;
                    let downstream_subscription = handler.into_subscription(track_alias);
                    send_test_object(session.clone(), downstream_subscription, payload).await?;
                }
                SessionEvent::ProtocolViolation() => bail!("publisher protocol violation"),
                SessionEvent::Disconnected() => return Ok(()),
                _ => {}
            }
        }
    })
}

/// Subscriber event loop that ACKs PUBLISH_NAMESPACE and reports each discovered
/// namespace back to the scenario through `discovered_tx`.
fn spawn_subscriber_namespace_discovery_loop(
    session: Arc<Session>,
    discovered_tx: tokio::sync::mpsc::UnboundedSender<TrackNamespace>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            let event = session.receive_event().await?;
            match event {
                SessionEvent::PublishNamespace(handler) => {
                    let namespace = handler.track_namespace.clone();
                    tracing::info!(
                        track_namespace = %namespace,
                        "subscriber received PUBLISH_NAMESPACE"
                    );
                    handler.ok().await?;
                    let _ = discovered_tx.send(namespace);
                }
                SessionEvent::ProtocolViolation() => bail!("subscriber protocol violation"),
                SessionEvent::Disconnected() => return Ok(()),
                _ => {}
            }
        }
    })
}

/// The only object reaches relay-a before relay-b subscribes upstream, so
/// relay-b's cache stays empty. The second subscriber joins relay-b's existing
/// upstream subscription, and its joining FETCH returns the object only if
/// relay-b advertises the upstream SUBSCRIBE_OK's Largest Location.
async fn run_joined_subscribe_joining_fetch_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(
        scenario = name,
        %publisher_url,
        %subscriber_url,
        %track_namespace,
        %track_name,
        "running joined subscribe joining fetch scenario"
    );

    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    let publisher = publisher_session.publisher();
    publisher
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let published = publisher
        .publish(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            moqt::publish::PublishOption::default(),
        )
        .await
        .context("publisher failed to publish track")?;
    send_test_object(publisher_session.clone(), published, TEST_PAYLOAD).await?;

    // Give relay-a time to cache the object and the namespace route time to
    // propagate to relay-b.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let first_session = connect_with_retry(subscriber_url).await?;
    let first_subscription = subscribe_largest_object(&first_session, track_namespace, track_name)
        .await
        .context("first subscriber failed to subscribe")?;
    let expected_largest = ContentExists::True {
        location: Location {
            group_id: 0,
            object_id: 0,
        },
    };
    if first_subscription.content_exists() != expected_largest {
        bail!(
            "relay-b did not report relay-a's largest to the first subscriber in {name}: {:?}",
            first_subscription.content_exists()
        );
    }

    let second_session = connect_with_retry(subscriber_url).await?;
    let second_subscription =
        subscribe_largest_object(&second_session, track_namespace, track_name)
            .await
            .context("second subscriber failed to subscribe")?;
    let fetched = tokio::time::timeout(
        Duration::from_secs(15),
        joining_fetch_payloads(&second_session, &second_subscription),
    )
    .await
    .context("timed out waiting for the joining fetch")??;

    if fetched != [TEST_PAYLOAD] {
        bail!(
            "unexpected joining fetch objects in {name}: expected [{:?}], got {:?}",
            TEST_PAYLOAD,
            fetched
        );
    }
    tracing::info!(
        scenario = name,
        "joined subscribe joining fetch scenario passed"
    );
    Ok(())
}

async fn subscribe_largest_object(
    session: &Session,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<Subscription> {
    let option = SubscribeOption::default();
    tracing::info!(%track_namespace, %track_name, "subscriber sending SUBSCRIBE");
    Ok(session
        .subscriber()
        .subscribe(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            option,
        )
        .await?)
}

async fn joining_fetch_payloads(
    session: &Session,
    subscription: &Subscription,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut subscriber = session.subscriber();
    let handle = subscriber
        .fetch_relative_joining(subscription, 0, FetchOption::default())
        .await
        .context("joining fetch was rejected")?;
    let mut receiver = subscriber.accept_fetch_receiver(&handle).await?;
    let mut payloads = Vec::new();
    loop {
        match receiver.receive().await? {
            Fetch::Object(object) => {
                tracing::info!(location = ?object.location, "joining fetch received object");
                payloads.push(object.payload.to_vec());
            }
            Fetch::UnknownRange { last } => bail!("unknown range through {last:?}"),
            Fetch::End => return Ok(payloads),
        }
    }
}

/// Publisher sends `count` objects in order on a single subgroup stream, then the
/// subscriber reads them back and the scenario verifies they arrive in the same
/// order with no gaps or reordering. Runs across two relays (relay-a -> relay-b).
async fn run_ordered_objects_scenario(
    name: &str,
    publisher_url: &str,
    subscriber_url: &str,
    track_namespace: &str,
    track_name: &str,
    count: usize,
) -> anyhow::Result<()> {
    tracing::info!(
        scenario = name,
        %publisher_url,
        %subscriber_url,
        %track_namespace,
        %track_name,
        count,
        "running ordered objects scenario"
    );

    let publisher_session = Arc::new(connect_with_retry(publisher_url).await?);
    publisher_session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(track_namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let publisher_task = spawn_ordered_objects_publisher_loop(publisher_session.clone(), count);

    // Give the namespace route time to propagate to the subscriber relay.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = Arc::new(connect_with_retry(subscriber_url).await?);
    let received = tokio::time::timeout(
        Duration::from_secs(30),
        subscribe_and_receive_ordered_objects(
            subscriber_session.clone(),
            track_namespace.to_string(),
            track_name.to_string(),
            count,
        ),
    )
    .await
    .context("timed out waiting for ordered objects")??;

    publisher_task.abort();

    if received.len() != count {
        bail!("expected {count} objects in {name}, got {}", received.len());
    }
    for (index, payload) in received.iter().enumerate() {
        let expected = ordered_object_payload(index);
        if payload != &expected {
            bail!(
                "ordered objects out of order in {name} at index {index}: expected {:?}, got {:?}",
                String::from_utf8_lossy(&expected),
                String::from_utf8_lossy(payload)
            );
        }
    }

    tracing::info!(
        scenario = name,
        count,
        "ordered objects scenario passed (received in order)"
    );
    Ok(())
}

/// Publisher event loop that answers each SUBSCRIBE by sending `count` ordered
/// objects (payload `ordered-object-{i}`) on a single subgroup stream.
fn spawn_ordered_objects_publisher_loop(
    session: Arc<Session>,
    count: usize,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            match session.receive_event().await? {
                SessionEvent::Subscribe(handler) => {
                    tracing::info!(
                        track_namespace = %handler.track_namespace,
                        track_name = %handler.track_name,
                        count,
                        "publisher received subscribe; sending ordered objects"
                    );
                    let track_alias = handler.ok(1_000_000, ContentExists::False).await?;
                    let downstream_subscription = handler.into_subscription(track_alias);
                    send_ordered_objects(session.clone(), downstream_subscription, count).await?;
                }
                SessionEvent::ProtocolViolation() => bail!("publisher protocol violation"),
                SessionEvent::Disconnected() => return Ok(()),
                _ => {}
            }
        }
    })
}

/// A Normal object of subgroup 0 of group 0, where every publisher in this
/// test sends.
fn group_zero_object(object_id: u64, payload: Bytes) -> Object {
    Object {
        location: Location {
            group_id: 0,
            object_id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 128,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload,
        ends_group: false,
    }
}

const GROUP_ZERO: SubgroupStart = SubgroupStart {
    group_id: 0,
    subgroup_id: 0,
    publisher_priority: 128,
    ends_group: false,
};

/// Sends `count` objects on one subgroup stream with sequential object ids.
async fn send_ordered_objects(
    session: Arc<Session>,
    downstream_subscription: Subscription,
    count: usize,
) -> anyhow::Result<()> {
    let stream_factory = session.publisher().create_stream(&downstream_subscription);
    let uninitialized = stream_factory
        .next(moqt::object::StreamPriority::NEUTRAL)
        .await?;
    let mut stream = uninitialized.start(GROUP_ZERO).await?;
    for index in 0..count {
        let payload = Bytes::from(ordered_object_payload(index));
        stream
            .send_object(&group_zero_object(index as u64, payload))
            .await?;
    }
    stream.close().await?;
    tracing::info!(count, "publisher sent ordered objects");
    Ok(())
}

/// Subscribes and reads exactly `count` payload objects in arrival order.
async fn subscribe_and_receive_ordered_objects(
    session: Arc<Session>,
    track_namespace: String,
    track_name: String,
    count: usize,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let option = SubscribeOption::default();
    tracing::info!(%track_namespace, %track_name, count, "subscriber sending SUBSCRIBE for ordered objects");
    let subscription = session
        .subscriber()
        .subscribe(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            option,
        )
        .await
        .context("subscriber failed to subscribe")?;
    let mut receiver = session
        .subscriber()
        .accept_data_receiver(&subscription)
        .await
        .context("subscriber failed to accept data receiver")?;

    let mut payloads = Vec::with_capacity(count);
    let Some(TrackData::Subgroup(mut stream)) = receiver.next().await? else {
        bail!("expected a subgroup stream for ordered objects");
    };
    while payloads.len() < count {
        let Some(subgroup) = stream.receive().await? else {
            bail!("stream ended before receiving {count} objects");
        };
        if let Subgroup::Object(object) = subgroup
            && !object.payload.is_empty()
        {
            payloads.push(object.payload.to_vec());
        }
    }
    tracing::info!(
        received = payloads.len(),
        "subscriber received ordered objects"
    );
    Ok(payloads)
}

fn ordered_object_payload(index: usize) -> Vec<u8> {
    format!("ordered-object-{index}").into_bytes()
}

async fn connect(url: &str) -> anyhow::Result<Session> {
    let endpoint = Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        versions: CLIENT_VERSIONS
            .get()
            .cloned()
            .unwrap_or_else(|| moqt::DEFAULT_VERSIONS.to_vec()),
        ..ClientConfig::default()
    })?;
    tracing::info!(url, "connecting to relay");
    let connecting = endpoint.connect(url).await?;
    connecting.await
}

fn relay_socket_addr(url: &str) -> anyhow::Result<SocketAddr> {
    let url = url::Url::from_str(url)?;
    let host = url.host_str().context("missing host")?;
    let port = url.port().unwrap_or(443);
    (host, port)
        .to_socket_addrs()?
        .next()
        .context("failed to resolve relay address")
}

async fn connect_with_retry(url: &str) -> anyhow::Result<Session> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last_error = None;

    while tokio::time::Instant::now() < deadline {
        match connect(url).await {
            Ok(session) => return Ok(session),
            Err(err) => {
                tracing::info!(?err, url, "relay is not ready yet");
                last_error = Some(err);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("failed to connect to {url}")))
}

fn spawn_publisher_event_loop(
    session: Arc<Session>,
    payload: &'static [u8],
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            let event = session.receive_event().await?;
            match event {
                SessionEvent::Subscribe(handler) => {
                    tracing::info!(
                        track_namespace = %handler.track_namespace,
                        track_name = %handler.track_name,
                        "publisher received subscribe"
                    );
                    handler.ok(1_000_000, ContentExists::False).await?;
                    let downstream_subscription = handler.into_subscription(0);
                    send_test_object(session.clone(), downstream_subscription, payload).await?;
                    return Ok(());
                }
                SessionEvent::ProtocolViolation() => bail!("publisher protocol violation"),
                SessionEvent::Disconnected() => bail!("publisher disconnected"),
                _ => {}
            }
        }
    })
}

async fn send_test_object(
    session: Arc<Session>,
    downstream_subscription: Subscription,
    payload: &'static [u8],
) -> anyhow::Result<()> {
    let stream_factory = session.publisher().create_stream(&downstream_subscription);
    let uninitialized = stream_factory
        .next(moqt::object::StreamPriority::NEUTRAL)
        .await?;
    let mut stream = uninitialized.start(GROUP_ZERO).await?;
    stream
        .send_object(&group_zero_object(0, Bytes::from_static(payload)))
        .await?;
    stream.close().await?;
    tracing::info!("publisher sent test object");
    Ok(())
}

fn spawn_subscriber_namespace_event_loop(
    session: Arc<Session>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        loop {
            let event = session.receive_event().await?;
            match event {
                SessionEvent::PublishNamespace(handler) => {
                    tracing::info!(
                        track_namespace = %handler.track_namespace,
                        "subscriber received PUBLISH_NAMESPACE"
                    );
                    handler.ok().await?;
                    tracing::info!(
                        track_namespace = %handler.track_namespace,
                        "subscriber sent PUBLISH_NAMESPACE_OK"
                    );
                }
                SessionEvent::ProtocolViolation() => bail!("subscriber protocol violation"),
                SessionEvent::Disconnected() => return Ok(()),
                _ => {}
            }
        }
    })
}

async fn subscribe_and_receive_one_object(
    session: Arc<Session>,
    track_namespace: String,
    track_name: String,
) -> anyhow::Result<Vec<u8>> {
    subscribe_and_receive_one_object_after_subscribe(
        session,
        track_namespace,
        track_name,
        || async { Ok(()) },
    )
    .await
}

async fn subscribe_and_receive_one_object_after_subscribe<F, Fut>(
    session: Arc<Session>,
    track_namespace: String,
    track_name: String,
    after_subscribe: F,
) -> anyhow::Result<Vec<u8>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let receive = async {
        let option = SubscribeOption::default();
        tracing::info!(
            %track_namespace,
            %track_name,
            "subscriber sending SUBSCRIBE"
        );
        let subscription = session
            .subscriber()
            .subscribe(
                TrackNamespace::from_fields(track_namespace.split('/')),
                TrackName::from(track_name),
                option,
            )
            .await
            .context("subscriber failed to subscribe")?;
        tracing::info!(
            track_alias = subscription.track_alias(),
            "subscriber received SUBSCRIBE_OK; accepting data receiver"
        );
        after_subscribe().await?;
        let mut receiver = session
            .subscriber()
            .accept_data_receiver(&subscription)
            .await
            .context("subscriber failed to accept data receiver")?;
        tracing::info!("subscriber accepted data receiver; waiting for object payload");

        loop {
            match receiver.next().await? {
                None => anyhow::bail!("the subscription ended before an object arrived"),
                Some(TrackData::Subgroup(mut stream)) => loop {
                    let Some(subgroup) = stream.receive().await? else {
                        anyhow::bail!("stream ended before receiving an object");
                    };
                    if let Subgroup::Object(object) = subgroup
                        && !object.payload.is_empty()
                    {
                        tracing::info!(
                            payload_len = object.payload.len(),
                            "subscriber received stream object"
                        );
                        return Ok(object.payload.to_vec());
                    }
                },
                Some(TrackData::Datagram(object)) if !object.payload.is_empty() => {
                    tracing::info!(
                        payload_len = object.payload.len(),
                        "subscriber received datagram object"
                    );
                    return Ok(object.payload.to_vec());
                }
                Some(TrackData::Datagram(_)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), receive)
        .await
        .context("timed out waiting for subscriber object")?
}

async fn delete_redis_keys(redis_url: &str, keys: &[String]) -> anyhow::Result<()> {
    let mut connection = redis_connection(redis_url).await?;
    let _: () = connection.del(keys).await?;
    Ok(())
}

async fn wait_for_hash_field(
    redis_url: &str,
    key: &str,
    field: &str,
    expected: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let value = hash_field(redis_url, key, field).await?;
        if value.as_deref() == expected {
            tracing::info!(key, field, ?expected, "observed redis hash field");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let actual = hash_field(redis_url, key, field).await?;
    bail!(
        "redis hash field mismatch for key={key} field={field}: expected {:?}, got {:?}",
        expected,
        actual
    )
}

async fn hash_field(redis_url: &str, key: &str, field: &str) -> anyhow::Result<Option<String>> {
    Ok(redis_connection(redis_url).await?.hget(key, field).await?)
}

async fn redis_connection(redis_url: &str) -> anyhow::Result<redis::aio::ConnectionManager> {
    let client = redis::Client::open(redis_url)?;
    Ok(redis::aio::ConnectionManager::new(client).await?)
}

// Route keys hold names in their draft-18 §1.5 form.
fn namespace_subscription_key(prefix: &str) -> String {
    let prefix = TrackNamespace::from_fields(prefix.split('/'));
    format!("route:subscriber:namespace:{prefix}")
}

fn namespace_publisher_key(track_namespace: &str) -> String {
    let track_namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    format!("route:publisher:namespace:{track_namespace}")
}

fn track_publisher_key(track_namespace: &str, track_name: &str) -> String {
    let track_namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    let track_name = TrackName::from(track_name);
    format!("route:publisher:track:{track_namespace}:{track_name}")
}

fn relay_key(relay_id: &str) -> String {
    format!("relay:{relay_id}")
}

fn scenario_namespace(base: &str, run_id: &str, scenario: &str) -> String {
    format!("{base}/{run_id}/{scenario}")
}

fn run_id() -> String {
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    format!("run-{millis}")
}
