use std::{
    env,
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, Session, Subscriber, Subscription,
    TrackName, TrackNamespace,
    fetch::{Fetch, FetchDataReceiver, FetchHandle},
    object::{
        ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus,
        StreamDataSenderFactory, Subgroup, SubgroupStart, TrackData,
    },
    subscribe::SubscribeOption,
};

const DEFAULT_RELAY_URL: &str = "moqt://127.0.0.1:4433";
const PUBLISHER_PRIORITY: u8 = 128;

/// `MOQT_E2E_RELAY_URL`, or relay-a of `docker compose`.
// tests/compat-e2e/run.sh sets it for released builds of the clients too, so do not rename it.
pub fn relay_url() -> String {
    env::var("MOQT_E2E_RELAY_URL").unwrap_or_else(|_| DEFAULT_RELAY_URL.to_string())
}

/// A session to `url` over QUIC with `config`.
pub async fn connect_with(url: &str, config: &ClientConfig) -> anyhow::Result<Session> {
    let endpoint = Endpoint::<QUIC>::create_client(config)?;
    endpoint.connect(url).await?.await
}

/// A session to `url` over QUIC that skips certificate verification.
pub async fn connect(url: &str) -> anyhow::Result<Session> {
    connect_with(
        url,
        &ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            ..ClientConfig::default()
        },
    )
    .await
}

/// Connects through `connect` until it succeeds, retrying for up to 30 s.
pub async fn retry_connect<F, Fut>(url: &str, connect: F) -> anyhow::Result<Session>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<Session>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    while tokio::time::Instant::now() < deadline {
        match connect().await {
            Ok(session) => return Ok(session),
            Err(error) => {
                tracing::info!(?error, url, "relay is not ready yet");
                last_error = Some(error);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("failed to connect to {url}")))
}

/// The header of subgroup 0 of `group_id`, the only subgroup the suites publish.
pub fn subgroup_zero(group_id: u64) -> SubgroupStart {
    SubgroupStart {
        group_id,
        subgroup_id: 0,
        publisher_priority: PUBLISHER_PRIORITY,
        ends_group: false,
        first_object: true,
    }
}

/// A Normal object of subgroup 0.
pub fn payload_object(group_id: u64, object_id: u64, payload: impl Into<Bytes>) -> Object {
    Object {
        location: Location {
            group_id,
            object_id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: PUBLISHER_PRIORITY,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: payload.into(),
        ends_group: false,
    }
}

/// A clock-based ID no earlier run shares, for track and namespace names.
pub fn unique_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    nanos.to_string()
}

/// Sends `count` Normal objects with object IDs 0..count in subgroup 0 of
/// `group_id`, then closes the stream.
pub async fn send_group<P: Into<Bytes>>(
    factory: &StreamDataSenderFactory,
    group_id: u64,
    count: u64,
    payload_of: impl Fn(u64) -> P,
) -> anyhow::Result<()> {
    let sender = factory.next(moqt::object::StreamPriority::NEUTRAL).await?;
    let mut stream = sender.start(subgroup_zero(group_id)).await?;
    for object_id in 0..count {
        let object = payload_object(group_id, object_id, payload_of(object_id));
        stream.send_object(&object).await?;
    }
    stream.close().await
}

/// Sends one Normal object as the only object of subgroup 0 of `group_id`, then closes the stream.
pub async fn send_object_at(
    session: &Session,
    subscription: &Subscription,
    group_id: u64,
    payload: impl Into<Bytes>,
) -> anyhow::Result<()> {
    let send = async {
        let stream_factory = session.publisher().create_stream(subscription);
        let uninitialized = stream_factory
            .next(moqt::object::StreamPriority::NEUTRAL)
            .await?;
        let mut stream = uninitialized.start(subgroup_zero(group_id)).await?;
        stream
            .send_object(&payload_object(group_id, 0, payload))
            .await?;
        stream.close().await
    };
    tokio::time::timeout(Duration::from_secs(15), send)
        .await
        .context("timed out sending the object")?
}

/// Subscribes to `track_name` in `track_namespace`, whose elements are joined by `/`.
pub async fn subscribe(
    session: &Session,
    track_namespace: &str,
    track_name: &str,
) -> anyhow::Result<Subscription> {
    tracing::info!(%track_namespace, %track_name, "subscriber sending SUBSCRIBE");
    let subscription = session
        .subscriber()
        .subscribe(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            SubscribeOption::default(),
        )
        .await
        .context("subscriber failed to subscribe")?;
    tracing::info!(
        track_alias = subscription.track_alias(),
        "subscriber received SUBSCRIBE_OK"
    );
    Ok(subscription)
}

/// The payload of the first non-empty object of `subscription`; fails after 15 s without one.
pub async fn receive_one_object(
    session: &Session,
    subscription: &Subscription,
) -> anyhow::Result<Vec<u8>> {
    let receive = async {
        let mut receiver = session
            .subscriber()
            .accept_data_receiver(subscription)
            .await
            .context("subscriber failed to accept data receiver")?;
        loop {
            match receiver.next().await? {
                None => bail!("the subscription ended before an object arrived"),
                Some(TrackData::Subgroup(mut stream)) => loop {
                    let Some(subgroup) = stream.receive().await? else {
                        bail!("stream ended before receiving an object");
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

/// Accepts the response stream of `handle` and receives every object on it; fails after 15 s.
/// The limit covers the accept: a stream reset before it is accepted never reaches it.
pub async fn accept_and_receive_fetch(
    subscriber: &mut Subscriber,
    handle: &FetchHandle,
) -> anyhow::Result<Vec<Object>> {
    let receive = async { receive_fetch(subscriber.accept_fetch_receiver(handle).await?).await };
    tokio::time::timeout(Duration::from_secs(15), receive)
        .await
        .context("timed out waiting for the FETCH stream")?
}

/// Receives every object of a FETCH until `Fetch::End`, failing on an unknown range.
pub async fn receive_fetch(mut receiver: FetchDataReceiver) -> anyhow::Result<Vec<Object>> {
    let mut objects = Vec::new();
    loop {
        match receiver.receive().await? {
            Fetch::Object(object) => {
                tracing::info!(
                    location = ?object.location,
                    status = ?object.status,
                    payload_len = object.payload.len(),
                    "received FETCH object"
                );
                objects.push(object);
            }
            Fetch::UnknownRange { last } => bail!("unknown range through {last:?}"),
            Fetch::End => return Ok(objects),
        }
    }
}
