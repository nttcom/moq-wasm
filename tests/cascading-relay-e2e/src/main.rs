use std::{
    future::Future,
    net::{SocketAddr, ToSocketAddrs},
    str::FromStr,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use e2e_client::{payload_object, subgroup_zero};
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, RequestErrorCode, Session, SessionEvent,
    Subscription, TerminationErrorCode, TrackName, TrackNamespace, TrackProperties, TrackReader,
    Version,
    fetch::{Fetch, FetchOption},
    namespace::NamespaceInterest,
    object::{ContentExists, KeyValuePair, Location, Subgroup, TrackData, VariantType},
    publish::PublishOption,
    subscribe::{FilterType, SubscribeOption},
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
const HANDOVER_EVENT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDOVER_PUBLISH_DONE_TIMEOUT: Duration = Duration::from_secs(5);
/// Well under the relay's default `RELAY_DRAIN_TIMEOUT_SECS` (30 s).
const RELAY_A_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The drafts every client offers, from `--moqt-versions`.
static CLIENT_VERSIONS: OnceLock<Vec<Version>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    All,
    ReconnectPublish,
    ReconnectSubscribe,
    Goaway,
}

#[derive(Debug)]
struct Config {
    relay_a_url: String,
    relay_b_url: String,
    redis_url: String,
    track_namespace: String,
    track_name: String,
    /// The drafts the clients offer, most preferred first.
    versions: Vec<Version>,
    scenario: Scenario,
    relay_a_container: Option<String>,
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
            scenario: Scenario::All,
            relay_a_container: None,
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
                "--scenario" => {
                    config.scenario = match value.as_str() {
                        "all" => Scenario::All,
                        "reconnect-publish" => Scenario::ReconnectPublish,
                        "reconnect-subscribe" => Scenario::ReconnectSubscribe,
                        "goaway" => Scenario::Goaway,
                        other => bail!(
                            "--scenario accepts all, reconnect-publish, reconnect-subscribe, goaway; got {other:?}"
                        ),
                    };
                }
                "--relay-a-container" => config.relay_a_container = Some(value),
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
    match config.scenario {
        Scenario::All => {
            run_existing_scenarios(&config, &run_id).await?;
            run_publish_reconnect_handover_scenario(
                "reconnect handover with PUBLISH relay-a to relay-b",
                &config.relay_a_url,
                &config.relay_b_url,
                &scenario_namespace(&config.track_namespace, &run_id, "reconnect-publish"),
                &config.track_name,
            )
            .await?;
            run_subscribe_reconnect_handover_scenario(
                "reconnect handover with namespace and SUBSCRIBE relay-a to relay-b",
                &config.relay_a_url,
                &config.relay_b_url,
                &scenario_namespace(&config.track_namespace, &run_id, "reconnect-subscribe"),
                &config.track_name,
            )
            .await?;
        }
        Scenario::ReconnectPublish => {
            run_publish_reconnect_handover_scenario(
                "reconnect handover with PUBLISH relay-a to relay-b",
                &config.relay_a_url,
                &config.relay_b_url,
                &scenario_namespace(&config.track_namespace, &run_id, "reconnect-publish"),
                &config.track_name,
            )
            .await?;
        }
        Scenario::ReconnectSubscribe => {
            run_subscribe_reconnect_handover_scenario(
                "reconnect handover with namespace and SUBSCRIBE relay-a to relay-b",
                &config.relay_a_url,
                &config.relay_b_url,
                &scenario_namespace(&config.track_namespace, &run_id, "reconnect-subscribe"),
                &config.track_name,
            )
            .await?;
        }
        Scenario::Goaway => {
            run_goaway_handover_scenario(
                "goaway handover relay-a to relay-b",
                &config,
                &scenario_namespace(&config.track_namespace, &run_id, "goaway"),
                &config.track_name,
            )
            .await?;
        }
    }

    tracing::info!("cascading relay e2e passed");
    println!("cascading relay e2e passed");
    Ok(())
}

async fn run_existing_scenarios(config: &Config, run_id: &str) -> anyhow::Result<()> {
    run_pub_sub_scenario(
        "single relay pub/sub",
        &config.relay_a_url,
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, run_id, "single"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "dual-a-to-b"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub relay-b to relay-a",
        &config.relay_b_url,
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, run_id, "dual-b-to-a"),
        &config.track_name,
        None,
        PublisherSetup::PublishNamespaceAndTrack,
    )
    .await?;

    run_pub_sub_scenario(
        "dual relay pub/sub caused by end subscriber subscribe",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "subscribe-caused"),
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
        &scenario_namespace(&config.track_namespace, run_id, "publish-only-a-to-b"),
        &config.track_name,
    )
    .await?;

    run_namespace_catalog_track_scenario(
        "dual relay namespace -> catalog -> track relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "catalog-track-a-to-b"),
        &config.track_name,
    )
    .await?;

    run_ordered_objects_scenario(
        "dual relay ordered objects relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "ordered-a-to-b"),
        &config.track_name,
        ORDERED_OBJECT_COUNT,
    )
    .await?;

    run_joined_subscribe_joining_fetch_scenario(
        "dual relay joining fetch on a joined upstream relay-a to relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "joined-joining-fetch"),
        &config.track_name,
    )
    .await?;

    if config.versions.contains(&Version::Draft18) {
        run_track_properties_scenario(
            "dual relay draft-18 track properties relay-a to relay-b",
            &config.relay_a_url,
            &config.relay_b_url,
            &scenario_namespace(&config.track_namespace, run_id, "track-properties"),
            &config.track_name,
        )
        .await?;

        run_rendezvous_scenario(
            "dual relay rendezvous: publisher on relay-a after a held SUBSCRIBE on relay-b",
            &config.relay_a_url,
            &config.relay_b_url,
            &scenario_namespace(&config.track_namespace, run_id, "rendezvous"),
            &config.track_name,
        )
        .await?;
    }

    run_prefix_scenario(
        "dual relay prefix matching: track below a namespace published on relay-a",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "prefix"),
        &config.track_name,
    )
    .await?;

    run_namespace_cleanup_scenario(
        &config.redis_url,
        "relay-b",
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "cleanup"),
        &config.track_name,
    )
    .await?;

    run_publisher_leave_scenario(
        &config.relay_a_url,
        &config.relay_b_url,
        &scenario_namespace(&config.track_namespace, run_id, "publisher-leave"),
    )
    .await?;

    run_lost_route_restore_scenario(
        &config.redis_url,
        "relay-a",
        &config.relay_a_url,
        &scenario_namespace(&config.track_namespace, run_id, "route-restore"),
    )
    .await?;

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
    let mut stream = uninitialized.start(subgroup_zero(0)).await?;
    for index in 0..count {
        stream
            .send_object(&payload_object(
                0,
                index as u64,
                ordered_object_payload(index),
            ))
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

fn handover_payload(index: usize) -> Vec<u8> {
    format!("handover-object-{index}").into_bytes()
}

async fn send_object_at(
    session: Arc<Session>,
    subscription: Subscription,
    group_id: u64,
    payload: Vec<u8>,
) -> anyhow::Result<()> {
    let stream_factory = session.publisher().create_stream(&subscription);
    let uninitialized = stream_factory
        .next(moqt::object::StreamPriority::NEUTRAL)
        .await?;
    let mut stream = uninitialized.start(subgroup_zero(group_id)).await?;
    stream
        .send_object(&payload_object(group_id, 0, Bytes::from(payload)))
        .await?;
    stream.close().await?;
    Ok(())
}

/// A publisher that announces its namespace and answers SUBSCRIBE, sending
/// objects when the scenario asks it to.
struct SubscribePublisher {
    session: Arc<Session>,
    subscription: Arc<tokio::sync::Mutex<Option<Subscription>>>,
    subscribed: tokio::sync::watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl SubscribePublisher {
    fn spawn(session: Arc<Session>) -> Self {
        let subscription = Arc::new(tokio::sync::Mutex::new(None));
        let (subscribed_sender, subscribed) = tokio::sync::watch::channel(false);
        let task_subscription = subscription.clone();
        let task_session = session.clone();
        let task = tokio::spawn(async move {
            if let Err(error) =
                run_subscribe_publisher(task_session, task_subscription, subscribed_sender).await
            {
                tracing::warn!(?error, "subscribe publisher event loop failed");
            }
        });
        Self {
            session,
            subscription,
            subscribed,
            task,
        }
    }

    async fn wait_subscribed(&self, timeout: Duration) -> anyhow::Result<()> {
        let mut subscribed = self.subscribed.clone();
        tokio::time::timeout(timeout, subscribed.wait_for(|subscribed| *subscribed))
            .await
            .context("timed out waiting for publisher to receive SUBSCRIBE")?
            .context("publisher subscribe notification closed")?;
        Ok(())
    }

    async fn send_object(&self, group_id: u64, payload: Vec<u8>) -> anyhow::Result<()> {
        let subscription = self
            .subscription
            .lock()
            .await
            .clone()
            .context("publisher has not received SUBSCRIBE yet")?;
        send_object_at(self.session.clone(), subscription, group_id, payload).await
    }

    fn close_with_error(&self, code: TerminationErrorCode, reason: &str) {
        self.session.close_with_error(code, reason);
    }
}

impl Drop for SubscribePublisher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run_subscribe_publisher(
    session: Arc<Session>,
    subscription: Arc<tokio::sync::Mutex<Option<Subscription>>>,
    subscribed: tokio::sync::watch::Sender<bool>,
) -> anyhow::Result<()> {
    loop {
        match session.receive_event().await? {
            SessionEvent::Subscribe(handler) => {
                tracing::info!(
                    track_namespace = %handler.track_namespace,
                    track_name = %handler.track_name,
                    "publisher received subscribe"
                );
                let track_alias = handler.ok(1_000_000, ContentExists::False).await?;
                let accepted = handler.into_subscription(track_alias);
                *subscription.lock().await = Some(accepted);
                subscribed.send_replace(true);
            }
            SessionEvent::Disconnected() => return Ok(()),
            SessionEvent::ProtocolViolation() => bail!("publisher protocol violation"),
            _ => {}
        }
    }
}

#[derive(Debug, Clone)]
struct ViewerObject {
    group_id: u64,
    object_id: u64,
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ViewerPublishDone {
    request_id: u64,
    code: String,
    reason: String,
}

enum ViewerEvent {
    Subscribed { request_id: u64 },
    Object(ViewerObject),
    ObjectsEnded,
    PublishDone(ViewerPublishDone),
    GoAway { new_session_uri: String },
    Disconnected,
    Failed(String),
}

enum ViewerMode {
    AcceptPublish {
        track_namespace: TrackNamespace,
        track_name: TrackName,
    },
    Subscribe,
}

struct Viewer {
    session: Arc<Session>,
    events_sender: tokio::sync::mpsc::UnboundedSender<ViewerEvent>,
    events: tokio::sync::mpsc::UnboundedReceiver<ViewerEvent>,
    event_task: tokio::task::JoinHandle<()>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    subscribed: bool,
    request_id: Option<u64>,
    objects: Vec<ViewerObject>,
    publish_done: Option<ViewerPublishDone>,
    go_away: Option<String>,
    disconnected: bool,
}

impl Viewer {
    async fn connect_publish_viewer(
        url: &str,
        namespace_prefix: TrackNamespace,
        track_namespace: TrackNamespace,
        track_name: TrackName,
    ) -> anyhow::Result<Self> {
        Self::connect(
            url,
            namespace_prefix,
            NamespaceInterest::NamespacesAndTracks,
            ViewerMode::AcceptPublish {
                track_namespace,
                track_name,
            },
        )
        .await
    }

    async fn connect_subscribe_viewer(
        url: &str,
        namespace_prefix: TrackNamespace,
    ) -> anyhow::Result<Self> {
        Self::connect(
            url,
            namespace_prefix,
            NamespaceInterest::Namespaces,
            ViewerMode::Subscribe,
        )
        .await
    }

    async fn connect(
        url: &str,
        namespace_prefix: TrackNamespace,
        interest: NamespaceInterest,
        mode: ViewerMode,
    ) -> anyhow::Result<Self> {
        let session = Arc::new(connect_with_retry(url).await?);
        let (events_sender, events) = tokio::sync::mpsc::unbounded_channel();
        let event_task = spawn_viewer_event_loop(session.clone(), mode, events_sender.clone());
        tokio::time::timeout(
            HANDOVER_EVENT_TIMEOUT,
            session
                .subscriber()
                .subscribe_namespace(namespace_prefix, interest),
        )
        .await
        .context("timed out waiting for viewer SUBSCRIBE_NAMESPACE_OK")?
        .context("viewer failed to subscribe namespace")?;
        Ok(Self {
            session,
            events_sender,
            events,
            event_task,
            reader_task: None,
            subscribed: false,
            request_id: None,
            objects: Vec::new(),
            publish_done: None,
            go_away: None,
            disconnected: false,
        })
    }

    async fn subscribe_track(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
    ) -> anyhow::Result<()> {
        let mut subscriber = self.session.subscriber();
        let subscription = tokio::time::timeout(
            HANDOVER_EVENT_TIMEOUT,
            subscriber.subscribe(track_namespace, track_name, SubscribeOption::default()),
        )
        .await
        .context("timed out waiting for viewer SUBSCRIBE_OK")?
        .context("viewer failed to subscribe track")?;
        self.request_id = Some(subscription.request_id());
        self.subscribed = true;
        let receiver = self
            .session
            .subscriber()
            .accept_data_receiver(&subscription)
            .await
            .context("viewer failed to accept data receiver")?;
        self.reader_task = Some(spawn_viewer_object_reader(
            TrackReader::new(receiver),
            self.events_sender.clone(),
        ));
        Ok(())
    }

    fn record_event(&mut self, event: ViewerEvent) -> anyhow::Result<()> {
        match event {
            ViewerEvent::Subscribed { request_id } => {
                self.subscribed = true;
                self.request_id = Some(request_id);
            }
            ViewerEvent::Object(object) => self.objects.push(object),
            ViewerEvent::ObjectsEnded => {}
            ViewerEvent::PublishDone(done) => {
                if self.publish_done.is_some() {
                    bail!("viewer received a second PUBLISH_DONE");
                }
                self.publish_done = Some(done);
            }
            ViewerEvent::GoAway { new_session_uri } => self.go_away = Some(new_session_uri),
            ViewerEvent::Disconnected => self.disconnected = true,
            ViewerEvent::Failed(error) => bail!("viewer failed: {error}"),
        }
        Ok(())
    }

    async fn receive_event_until(
        &mut self,
        deadline: tokio::time::Instant,
        what: &str,
    ) -> anyhow::Result<ViewerEvent> {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .with_context(|| format!("timed out waiting for {what}"))?;
        tokio::time::timeout(remaining, self.events.recv())
            .await
            .with_context(|| format!("timed out waiting for {what}"))?
            .context("viewer event stream closed")
    }

    async fn wait_for_subscribed(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.subscribed {
                return Ok(());
            }
            if let Some(done) = &self.publish_done {
                bail!(
                    "viewer got PUBLISH_DONE ({}) before accepting the track: {}",
                    done.code,
                    done.reason
                );
            }
            if self.disconnected {
                bail!("viewer disconnected before accepting the track");
            }
            let event = self
                .receive_event_until(deadline, "viewer track subscription")
                .await?;
            self.record_event(event)?;
        }
    }

    async fn wait_for_payload(&mut self, payload: &[u8], timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.objects.iter().any(|object| object.payload == payload) {
                return Ok(());
            }
            if let Some(done) = &self.publish_done {
                bail!(
                    "viewer got PUBLISH_DONE ({}) before payload {:?}: {}",
                    done.code,
                    String::from_utf8_lossy(payload),
                    done.reason
                );
            }
            if self.disconnected {
                bail!(
                    "viewer disconnected before payload {:?}",
                    String::from_utf8_lossy(payload)
                );
            }
            let what = format!("payload {:?}", String::from_utf8_lossy(payload));
            let event = self.receive_event_until(deadline, &what).await?;
            self.record_event(event)?;
        }
    }

    /// Waits up to `timeout` for `payload`; returns `false` if it did not
    /// arrive in time so a caller can trigger another object instead of
    /// sleeping.
    async fn try_wait_for_payload(
        &mut self,
        payload: &[u8],
        timeout: Duration,
    ) -> anyhow::Result<bool> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.objects.iter().any(|object| object.payload == payload) {
                return Ok(true);
            }
            if let Some(done) = &self.publish_done {
                bail!(
                    "viewer got PUBLISH_DONE ({}) before payload {:?}: {}",
                    done.code,
                    String::from_utf8_lossy(payload),
                    done.reason
                );
            }
            if self.disconnected {
                bail!(
                    "viewer disconnected before payload {:?}",
                    String::from_utf8_lossy(payload)
                );
            }
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now())
            else {
                return Ok(false);
            };
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Err(_) => return Ok(false),
                Ok(None) => bail!("viewer event stream closed"),
                Ok(Some(event)) => self.record_event(event)?,
            }
        }
    }

    fn assert_no_publish_done(&mut self) -> anyhow::Result<()> {
        while let Ok(event) = self.events.try_recv() {
            self.record_event(event)?;
        }
        if let Some(done) = &self.publish_done {
            bail!(
                "viewer got PUBLISH_DONE ({}) while the publisher was still publishing: {}",
                done.code,
                done.reason
            );
        }
        if self.disconnected {
            bail!("viewer disconnected while the publisher was still publishing");
        }
        Ok(())
    }

    async fn wait_for_publish_done(
        &mut self,
        timeout: Duration,
    ) -> anyhow::Result<ViewerPublishDone> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(done) = &self.publish_done {
                if let Some(expected) = self.request_id
                    && done.request_id != expected
                {
                    bail!(
                        "viewer got PUBLISH_DONE for request {}, not subscription {}",
                        done.request_id,
                        expected
                    );
                }
                return Ok(done.clone());
            }
            if self.disconnected {
                bail!("viewer disconnected before PUBLISH_DONE");
            }
            let event = self
                .receive_event_until(deadline, "viewer PUBLISH_DONE")
                .await?;
            self.record_event(event)?;
        }
    }

    async fn wait_for_go_away(&mut self, timeout: Duration) -> anyhow::Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(new_session_uri) = &self.go_away {
                return Ok(new_session_uri.clone());
            }
            if self.disconnected {
                bail!("viewer disconnected before GOAWAY");
            }
            let event = self.receive_event_until(deadline, "viewer GOAWAY").await?;
            self.record_event(event)?;
        }
    }

    fn assert_objects(&self, expected: &[Vec<u8>]) -> anyhow::Result<()> {
        let actual_payloads: Vec<String> = self
            .objects
            .iter()
            .map(|object| String::from_utf8_lossy(&object.payload).into_owned())
            .collect();
        let expected_payloads: Vec<String> = expected
            .iter()
            .map(|payload| String::from_utf8_lossy(payload).into_owned())
            .collect();
        if actual_payloads != expected_payloads {
            bail!("unexpected objects: expected {expected_payloads:?}, got {actual_payloads:?}");
        }
        for (index, object) in self.objects.iter().enumerate() {
            if object.group_id != index as u64 || object.object_id != 0 {
                bail!(
                    "object order gap at index {index}: got group_id={} object_id={}",
                    object.group_id,
                    object.object_id
                );
            }
        }
        Ok(())
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.event_task.abort();
        if let Some(task) = &self.reader_task {
            task.abort();
        }
        self.session
            .close_with_error(TerminationErrorCode::NoError, "viewer dropped");
    }
}

fn spawn_viewer_event_loop(
    session: Arc<Session>,
    mode: ViewerMode,
    events_sender: tokio::sync::mpsc::UnboundedSender<ViewerEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = run_viewer_event_loop(session, mode, events_sender.clone()).await {
            let _ = events_sender.send(ViewerEvent::Failed(format!("{error:#}")));
        }
    })
}

async fn run_viewer_event_loop(
    session: Arc<Session>,
    mode: ViewerMode,
    events_sender: tokio::sync::mpsc::UnboundedSender<ViewerEvent>,
) -> anyhow::Result<()> {
    let mut accepted_publish = false;
    loop {
        match session.receive_event().await? {
            SessionEvent::PublishNamespace(handler) => {
                handler.ok().await?;
            }
            SessionEvent::PublishNamespaceDone(_) => {}
            SessionEvent::Publish(handler) => {
                let ViewerMode::AcceptPublish {
                    track_namespace,
                    track_name,
                } = &mode
                else {
                    let _ = handler
                        .error(
                            RequestErrorCode::NotSupported,
                            "unexpected PUBLISH".to_string(),
                        )
                        .await;
                    continue;
                };
                if &handler.track_namespace != track_namespace || &handler.track_name != track_name
                {
                    let _ = handler
                        .error(
                            RequestErrorCode::TrackDoesNotExist,
                            "unexpected track".to_string(),
                        )
                        .await;
                    continue;
                }
                if accepted_publish {
                    let _ = handler
                        .error(
                            RequestErrorCode::DuplicateSubscription,
                            "already accepted".to_string(),
                        )
                        .await;
                    continue;
                }
                let subscription = handler.ok(128, FilterType::LargestObject, true).await?;
                handler.accept_data_receiver().await;
                let request_id = subscription.request_id();
                let mut subscriber = session.subscriber();
                let receiver = subscriber.accept_data_receiver(&subscription).await?;
                let _ = events_sender.send(ViewerEvent::Subscribed { request_id });
                spawn_viewer_object_reader(TrackReader::new(receiver), events_sender.clone());
                accepted_publish = true;
            }
            SessionEvent::PublishDone(handler) => {
                let _ = events_sender.send(ViewerEvent::PublishDone(ViewerPublishDone {
                    request_id: handler.request_id(),
                    code: handler.status_code().name().to_string(),
                    reason: handler.error_reason().to_string(),
                }));
            }
            SessionEvent::GoAway(handler) => {
                let _ = events_sender.send(ViewerEvent::GoAway {
                    new_session_uri: handler.new_session_uri().to_string(),
                });
            }
            SessionEvent::Disconnected() => {
                let _ = events_sender.send(ViewerEvent::Disconnected);
                return Ok(());
            }
            SessionEvent::ProtocolViolation() => bail!("viewer protocol violation"),
            _ => {}
        }
    }
}

fn spawn_viewer_object_reader(
    mut reader: TrackReader,
    events_sender: tokio::sync::mpsc::UnboundedSender<ViewerEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match reader.next_object().await {
                Ok(Some(object)) => {
                    let _ = events_sender.send(ViewerEvent::Object(ViewerObject {
                        group_id: object.group_id,
                        object_id: object.object_id,
                        payload: object.payload.to_vec(),
                    }));
                }
                Ok(None) => {
                    let _ = events_sender.send(ViewerEvent::ObjectsEnded);
                    return;
                }
                Err(error) => {
                    let _ = events_sender.send(ViewerEvent::Failed(error.to_string()));
                    return;
                }
            }
        }
    })
}

async fn wait_for_session_go_away(session: &Session, timeout: Duration) -> anyhow::Result<String> {
    tokio::time::timeout(timeout, async {
        loop {
            match session.receive_event().await? {
                SessionEvent::GoAway(handler) => {
                    return Ok(handler.new_session_uri().to_string());
                }
                SessionEvent::Disconnected() => bail!("session disconnected before GOAWAY"),
                SessionEvent::ProtocolViolation() => {
                    bail!("session protocol violation before GOAWAY")
                }
                _ => {}
            }
        }
    })
    .await
    .context("timed out waiting for GOAWAY")?
}

/// `localhost` can resolve to `::1` first, so any of its addresses may match.
fn assert_goaway_names_relay(new_session_uri: &str, relay_b_url: &str) -> anyhow::Result<()> {
    let goaway_addresses = relay_socket_addrs(new_session_uri).with_context(|| {
        format!("GOAWAY new session URI {new_session_uri:?} is not a usable relay URL")
    })?;
    let expected_address = relay_socket_addr(relay_b_url)?;
    if !goaway_addresses.contains(&expected_address) {
        bail!(
            "GOAWAY named {new_session_uri} ({goaway_addresses:?}), expected relay-b {relay_b_url} ({expected_address})"
        );
    }
    Ok(())
}

async fn signal_relay_a_drain(container: &str) -> anyhow::Result<()> {
    let status = tokio::process::Command::new("docker")
        .args(["kill", "--signal=SIGTERM", container])
        .status()
        .await
        .context("failed to run docker kill for relay-a")?;
    if !status.success() {
        bail!("docker kill --signal=SIGTERM {container} failed: {status}");
    }
    Ok(())
}

async fn wait_for_relay_a_exit(container: &str) -> anyhow::Result<()> {
    let output = tokio::time::timeout(RELAY_A_EXIT_TIMEOUT, async {
        tokio::process::Command::new("docker")
            .args(["wait", container])
            .kill_on_drop(true)
            .output()
            .await
    })
    .await
    .context("relay-a did not exit before RELAY_DRAIN_TIMEOUT_SECS")?
    .context("failed to run docker wait for relay-a")?;
    if !output.status.success() {
        bail!(
            "docker wait for relay-a failed: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    tracing::info!(
        container,
        exit_code = %String::from_utf8_lossy(&output.stdout).trim(),
        "relay-a exited after drain"
    );
    Ok(())
}

async fn run_publish_reconnect_handover_scenario(
    name: &str,
    relay_a_url: &str,
    relay_b_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(scenario = name, %track_namespace, "running publish reconnect handover scenario");
    let namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    let track = TrackName::from(track_name);
    let before = handover_payload(0);

    let mut viewer_a = Viewer::connect_publish_viewer(
        relay_a_url,
        namespace.clone(),
        namespace.clone(),
        track.clone(),
    )
    .await?;
    let mut viewer_b = Viewer::connect_publish_viewer(
        relay_b_url,
        namespace.clone(),
        namespace.clone(),
        track.clone(),
    )
    .await?;

    let old_session = Arc::new(connect_with_retry(relay_a_url).await?);
    let old_subscription = old_session
        .publisher()
        .publish(namespace.clone(), track.clone(), PublishOption::default())
        .await
        .context("publisher failed to publish track on relay-a")?;
    viewer_a.wait_for_subscribed(HANDOVER_EVENT_TIMEOUT).await?;
    viewer_b.wait_for_subscribed(HANDOVER_EVENT_TIMEOUT).await?;

    send_object_at(
        old_session.clone(),
        old_subscription.clone(),
        0,
        before.clone(),
    )
    .await?;
    viewer_a
        .wait_for_payload(&before, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_payload(&before, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;

    let new_session = Arc::new(connect_with_retry(relay_b_url).await?);
    let new_subscription = new_session
        .publisher()
        .publish(namespace.clone(), track.clone(), PublishOption::default())
        .await
        .context("publisher failed to publish track on relay-b")?;

    // The new PUBLISH is forwarded to relay-a asynchronously. Keep sending
    // objects from the new session while the old one is open until relay-a's
    // viewer receives one, so both relays accepted the new PUBLISH before the
    // old session closes.
    let during_deadline = tokio::time::Instant::now() + HANDOVER_EVENT_TIMEOUT;
    let mut during_index = 1usize;
    let during = loop {
        if tokio::time::Instant::now() >= during_deadline {
            bail!(
                "relay-a viewer did not receive an object from the new publisher while the old session was open"
            );
        }
        let payload = handover_payload(during_index);
        send_object_at(
            new_session.clone(),
            new_subscription.clone(),
            during_index as u64,
            payload.clone(),
        )
        .await?;
        viewer_b
            .wait_for_payload(&payload, HANDOVER_EVENT_TIMEOUT)
            .await?;
        let attempt_timeout = during_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(500));
        if viewer_a
            .try_wait_for_payload(&payload, attempt_timeout)
            .await?
        {
            break payload;
        }
        during_index += 1;
    };
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;

    old_session.close_with_error(TerminationErrorCode::NoError, "handover");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, old_session.closed())
        .await
        .context("old publisher session did not close")?;
    drop(old_subscription);

    let after_index = during_index + 1;
    let after = handover_payload(after_index);
    send_object_at(
        new_session.clone(),
        new_subscription.clone(),
        after_index as u64,
        after.clone(),
    )
    .await?;
    viewer_a
        .wait_for_payload(&after, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_payload(&after, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;
    viewer_a.wait_for_payload(&during, Duration::ZERO).await?;
    viewer_b.wait_for_payload(&during, Duration::ZERO).await?;

    new_session.close_with_error(TerminationErrorCode::NoError, "handover done");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, new_session.closed())
        .await
        .context("new publisher session did not close")?;
    drop(new_subscription);
    viewer_a
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;

    tracing::info!(
        scenario = name,
        "publish reconnect handover scenario passed"
    );
    Ok(())
}

async fn run_subscribe_reconnect_handover_scenario(
    name: &str,
    relay_a_url: &str,
    relay_b_url: &str,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    tracing::info!(scenario = name, %track_namespace, "running subscribe reconnect handover scenario");
    let namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    let track = TrackName::from(track_name);
    let before = handover_payload(0);

    let mut viewer_a = Viewer::connect_subscribe_viewer(relay_a_url, namespace.clone()).await?;
    let mut viewer_b = Viewer::connect_subscribe_viewer(relay_b_url, namespace.clone()).await?;

    let old_session = Arc::new(connect_with_retry(relay_a_url).await?);
    let old_publisher = SubscribePublisher::spawn(old_session.clone());
    old_session
        .publisher()
        .publish_namespace(namespace.clone())
        .await
        .context("publisher failed to publish namespace on relay-a")?;
    viewer_a
        .subscribe_track(namespace.clone(), track.clone())
        .await?;
    viewer_b
        .subscribe_track(namespace.clone(), track.clone())
        .await?;
    old_publisher
        .wait_subscribed(HANDOVER_EVENT_TIMEOUT)
        .await?;

    old_publisher.send_object(0, before.clone()).await?;
    viewer_a
        .wait_for_payload(&before, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_payload(&before, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;

    let new_session = Arc::new(connect_with_retry(relay_b_url).await?);
    let new_publisher = SubscribePublisher::spawn(new_session.clone());
    new_session
        .publisher()
        .publish_namespace(namespace.clone())
        .await
        .context("publisher failed to publish namespace on relay-b")?;
    new_publisher
        .wait_subscribed(HANDOVER_EVENT_TIMEOUT)
        .await?;

    // relay-a subscribes to relay-b's track when the new namespace
    // announcement arrives. Keep sending objects from the new session while
    // the old one is open until relay-a's viewer receives one, so its
    // upstream subscription is established before the old session closes.
    let during_deadline = tokio::time::Instant::now() + HANDOVER_EVENT_TIMEOUT;
    let mut during_index = 1usize;
    let during = loop {
        if tokio::time::Instant::now() >= during_deadline {
            bail!(
                "relay-a viewer did not receive an object from the new publisher while the old session was open"
            );
        }
        let payload = handover_payload(during_index);
        new_publisher
            .send_object(during_index as u64, payload.clone())
            .await?;
        viewer_b
            .wait_for_payload(&payload, HANDOVER_EVENT_TIMEOUT)
            .await?;
        let attempt_timeout = during_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(500));
        if viewer_a
            .try_wait_for_payload(&payload, attempt_timeout)
            .await?
        {
            break payload;
        }
        during_index += 1;
    };
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;

    old_publisher.close_with_error(TerminationErrorCode::NoError, "handover");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, old_session.closed())
        .await
        .context("old publisher session did not close")?;
    drop(old_publisher);

    let after_index = during_index + 1;
    let after = handover_payload(after_index);
    new_publisher
        .send_object(after_index as u64, after.clone())
        .await?;
    viewer_a
        .wait_for_payload(&after, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_payload(&after, HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;
    viewer_a.wait_for_payload(&during, Duration::ZERO).await?;
    viewer_b.wait_for_payload(&during, Duration::ZERO).await?;

    new_publisher.close_with_error(TerminationErrorCode::NoError, "handover done");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, new_session.closed())
        .await
        .context("new publisher session did not close")?;
    drop(new_publisher);
    viewer_a
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;

    tracing::info!(
        scenario = name,
        "subscribe reconnect handover scenario passed"
    );
    Ok(())
}

async fn run_goaway_handover_scenario(
    name: &str,
    config: &Config,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<()> {
    let container = config
        .relay_a_container
        .as_deref()
        .context("--scenario goaway requires --relay-a-container")?;
    tracing::info!(
        scenario = name,
        %track_namespace,
        container,
        "running goaway handover scenario"
    );
    let namespace = TrackNamespace::from_fields(track_namespace.split('/'));
    let track = TrackName::from(track_name);
    let payloads: Vec<Vec<u8>> = (0..5).map(handover_payload).collect();

    let mut viewer_a = Viewer::connect_publish_viewer(
        &config.relay_a_url,
        namespace.clone(),
        namespace.clone(),
        track.clone(),
    )
    .await?;
    let mut viewer_b = Viewer::connect_publish_viewer(
        &config.relay_b_url,
        namespace.clone(),
        namespace.clone(),
        track.clone(),
    )
    .await?;

    let old_session = Arc::new(connect_with_retry(&config.relay_a_url).await?);
    let old_subscription = old_session
        .publisher()
        .publish(namespace.clone(), track.clone(), PublishOption::default())
        .await
        .context("publisher failed to publish track on relay-a")?;
    viewer_a.wait_for_subscribed(HANDOVER_EVENT_TIMEOUT).await?;
    viewer_b.wait_for_subscribed(HANDOVER_EVENT_TIMEOUT).await?;

    send_object_at(
        old_session.clone(),
        old_subscription.clone(),
        0,
        payloads[0].clone(),
    )
    .await?;
    viewer_a
        .wait_for_payload(&payloads[0], HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b
        .wait_for_payload(&payloads[0], HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a.assert_no_publish_done()?;
    viewer_b.assert_no_publish_done()?;

    signal_relay_a_drain(container).await?;
    let publisher_goaway = wait_for_session_go_away(&old_session, HANDOVER_EVENT_TIMEOUT)
        .await
        .context("publisher did not get GOAWAY from relay-a")?;
    assert_goaway_names_relay(&publisher_goaway, &config.relay_b_url)?;
    let viewer_goaway = viewer_a
        .wait_for_go_away(HANDOVER_EVENT_TIMEOUT)
        .await
        .context("relay-a viewer did not get GOAWAY from relay-a")?;
    assert_goaway_names_relay(&viewer_goaway, &config.relay_b_url)?;
    tracing::info!(
        scenario = name,
        %publisher_goaway,
        %viewer_goaway,
        "GOAWAY named relay-b"
    );

    let new_session = Arc::new(connect_with_retry(&config.relay_b_url).await?);
    let new_subscription = new_session
        .publisher()
        .publish(namespace.clone(), track.clone(), PublishOption::default())
        .await
        .context("publisher failed to publish track on relay-b")?;
    send_object_at(
        new_session.clone(),
        new_subscription.clone(),
        1,
        payloads[1].clone(),
    )
    .await?;
    viewer_b
        .wait_for_payload(&payloads[1], HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_b.assert_no_publish_done()?;

    old_session.close_with_error(TerminationErrorCode::NoError, "goaway handover");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, old_session.closed())
        .await
        .context("old publisher session did not close")?;
    drop(old_subscription);

    let mut migrated_viewer = Viewer::connect_publish_viewer(
        &config.relay_b_url,
        namespace.clone(),
        namespace.clone(),
        track.clone(),
    )
    .await?;
    migrated_viewer
        .wait_for_subscribed(HANDOVER_EVENT_TIMEOUT)
        .await?;
    viewer_a
        .session
        .close_with_error(TerminationErrorCode::NoError, "goaway handover");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, viewer_a.session.closed())
        .await
        .context("old relay-a viewer session did not close")?;
    drop(viewer_a);

    wait_for_relay_a_exit(container).await?;

    for (index, payload) in payloads.iter().enumerate().skip(2) {
        send_object_at(
            new_session.clone(),
            new_subscription.clone(),
            index as u64,
            payload.clone(),
        )
        .await?;
        viewer_b
            .wait_for_payload(payload, HANDOVER_EVENT_TIMEOUT)
            .await?;
        migrated_viewer
            .wait_for_payload(payload, HANDOVER_EVENT_TIMEOUT)
            .await?;
        viewer_b.assert_no_publish_done()?;
        migrated_viewer.assert_no_publish_done()?;
    }
    viewer_b.assert_objects(&payloads)?;
    viewer_b.assert_no_publish_done()?;
    migrated_viewer.assert_no_publish_done()?;

    new_session.close_with_error(TerminationErrorCode::NoError, "handover done");
    tokio::time::timeout(HANDOVER_EVENT_TIMEOUT, new_session.closed())
        .await
        .context("new publisher session did not close")?;
    drop(new_subscription);
    viewer_b
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;
    migrated_viewer
        .wait_for_publish_done(HANDOVER_PUBLISH_DONE_TIMEOUT)
        .await?;

    tracing::info!(scenario = name, "goaway handover scenario passed");
    Ok(())
}

async fn connect(url: &str) -> anyhow::Result<Session> {
    let endpoint = Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        follow_go_away: false,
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
    relay_socket_addrs(url)?
        .first()
        .copied()
        .context("failed to resolve relay address")
}

fn relay_socket_addrs(url: &str) -> anyhow::Result<Vec<SocketAddr>> {
    let url = url::Url::from_str(url)?;
    let host = url.host_str().context("missing host")?;
    let port = url.port().unwrap_or(443);
    Ok((host, port).to_socket_addrs()?.collect())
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
    let mut stream = uninitialized.start(subgroup_zero(0)).await?;
    stream
        .send_object(&payload_object(0, 0, Bytes::from_static(payload)))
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
