//! Manual e2e for per-object dedup when the same track is published twice.
//!
//!   1. alice publishes group 0 (o0..o4) on a track, then disconnects.
//!   2. alice publishes the same Full Track Name and group 0 again.
//!   3. bob FETCHes the whole of group 0 and must receive exactly o0..o4.
//!
//! Without dedup the relay appends the second group 0 after the first, so the
//! fetch returns 10 objects (each object id 0..4 twice) and the assertion fails.
//!
//! Then a republish with other payloads, and on a second track an object whose
//! Immutable Extensions hold Immutable Extensions, must each make the relay
//! answer a FETCH with MALFORMED_TRACK.
//!
//! Run a relay on localhost:4433, then `cargo run -p object-dedup-e2e`.

use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, RequestErrorCode, RequestFailure,
    Session, TrackName, TrackNamespace,
    fetch::{Fetch, FetchDataReceiver, FetchOption},
    object::{
        ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus,
        StreamDataSenderFactory, SubgroupStart,
    },
    publish::PublishOption,
};

const DEFAULT_RELAY_URL: &str = "moqt://127.0.0.1:4433";
const NAMESPACE: &str = "anon/room/main";
const PUBLISHER_PRIORITY: u8 = 128;
const GROUP_ID: u64 = 0;
const OBJECTS_PER_GROUP: u64 = 5;

async fn new_session() -> anyhow::Result<Session> {
    let relay_url =
        env::var("MOQT_E2E_RELAY_URL").unwrap_or_else(|_| DEFAULT_RELAY_URL.to_string());
    let endpoint = Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        ..ClientConfig::default()
    })?;
    let connecting = endpoint.connect(&relay_url).await?;
    connecting.await
}

/// A fresh track name per run so a relay's persistent cache (it never evicts)
/// is not polluted by objects from earlier runs of this test.
fn unique_track_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("data-{}", nanos)
}

fn object_payload(obj_id: u64) -> String {
    format!("alice:g{}:o{}", GROUP_ID, obj_id)
}

/// A Normal object of subgroup 0, the only subgroup this test publishes.
fn payload_object(group_id: u64, object_id: u64, priority: u8, payload: String) -> Object {
    Object {
        location: Location {
            group_id,
            object_id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: priority,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: payload.into(),
        ends_group: false,
    }
}

fn subgroup_zero(group_id: u64, priority: u8) -> SubgroupStart {
    SubgroupStart {
        group_id,
        subgroup_id: 0,
        publisher_priority: priority,
        ends_group: false,
    }
}

async fn send_group(
    factory: &StreamDataSenderFactory,
    attempt: &str,
    payload_of: impl Fn(u64) -> String,
) -> anyhow::Result<()> {
    let sender = factory.next(moqt::object::StreamPriority::NEUTRAL).await?;
    let mut stream = sender
        .start(subgroup_zero(GROUP_ID, PUBLISHER_PRIORITY))
        .await?;
    for obj_id in 0..OBJECTS_PER_GROUP {
        let object = payload_object(GROUP_ID, obj_id, PUBLISHER_PRIORITY, payload_of(obj_id));
        stream.send_object(&object).await?;
        tracing::info!("[alice:{}] sent g{}:o{}", attempt, GROUP_ID, obj_id);
    }
    stream.close().await
}

/// Connects, PUBLISHes the track, sends group 0, then drops the session
/// (disconnect). The trailing sleep lets the relay ingest the objects and, on
/// return, tear the session down before the next publish.
async fn publish_once(
    track_name: &str,
    attempt: &str,
    payload_of: impl Fn(u64) -> String,
) -> anyhow::Result<()> {
    let session = new_session().await?;
    let publisher = session.publisher();
    let subscription = publisher
        .publish(
            TrackNamespace::from_fields(NAMESPACE.split('/')),
            TrackName::from(track_name),
            PublishOption::default(),
        )
        .await?;
    tracing::info!("[alice:{}] publish ok", attempt);
    let factory = publisher.create_stream(&subscription);
    send_group(&factory, attempt, payload_of).await?;
    tracing::info!(
        "[alice:{}] group sent; waiting for relay to ingest",
        attempt
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// Publishes one object whose Immutable Extensions hold another Immutable
/// Extensions header (draft-14 §11.2, draft-18 §12.7), then disconnects.
async fn publish_malformed_immutable_extensions(track_name: &str) -> anyhow::Result<()> {
    let session = new_session().await?;
    let publisher = session.publisher();
    let subscription = publisher
        .publish(
            TrackNamespace::from_fields(NAMESPACE.split('/')),
            TrackName::from(track_name),
            PublishOption::default(),
        )
        .await?;
    let factory = publisher.create_stream(&subscription);
    let mut stream = factory
        .next(moqt::object::StreamPriority::NEUTRAL)
        .await?
        .start(subgroup_zero(GROUP_ID, PUBLISHER_PRIORITY))
        .await?;
    let mut object = payload_object(GROUP_ID, 0, PUBLISHER_PRIORITY, object_payload(0));
    // Type 0xB, length 0: Immutable Extensions inside Immutable Extensions.
    object
        .extension_headers
        .push_immutable_extension(vec![0x0B, 0x00].into());
    stream.send_object(&object).await?;
    stream.close().await?;
    tracing::info!("[alice:immutable] sent g{}:o0", GROUP_ID);
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// Fails unless a FETCH of the whole of group 0 is refused with
/// MALFORMED_TRACK.
async fn expect_malformed_fetch(track_name: &str) -> anyhow::Result<()> {
    let session = new_session().await?;
    let mut subscriber = session.subscriber();
    let whole_group = Location {
        group_id: GROUP_ID,
        object_id: 0,
    };
    let error = match run_fetch(&mut subscriber, track_name, whole_group, whole_group).await {
        Err(error) => error,
        Ok(received) => anyhow::bail!(
            "fetch on a malformed track must fail, but returned {} objects: {:?}",
            received.len(),
            received
        ),
    };
    anyhow::ensure!(
        matches!(
            error.downcast_ref::<RequestFailure>(),
            Some(RequestFailure::Rejected {
                code: RequestErrorCode::MalformedTrack,
                ..
            })
        ),
        "fetch on a malformed track must fail with MALFORMED_TRACK; got: {error:#}"
    );
    Ok(())
}

/// Runs one standalone FETCH and returns the received (group_id, object_id,
/// payload) in delivery order.
async fn run_fetch(
    subscriber: &mut moqt::Subscriber,
    track_name: &str,
    start: Location,
    end: Location,
) -> anyhow::Result<Vec<(u64, u64, String)>> {
    let handle = subscriber
        .fetch(
            TrackNamespace::from_fields(NAMESPACE.split('/')),
            TrackName::from(track_name),
            start,
            end,
            FetchOption::default(),
        )
        .await?;
    let mut receiver: FetchDataReceiver = subscriber.accept_fetch_receiver(&handle).await?;
    let mut received = Vec::new();
    loop {
        match receiver.receive().await {
            Ok(Fetch::Object(obj)) => {
                let payload = if obj.payload.is_empty() {
                    format!("{:?}", obj.status)
                } else {
                    String::from_utf8_lossy(&obj.payload).to_string()
                };
                tracing::info!(
                    "[bob] g{}:o{} = {}",
                    obj.location.group_id,
                    obj.location.object_id,
                    payload
                );
                received.push((obj.location.group_id, obj.location.object_id, payload));
            }
            Ok(Fetch::UnknownRange { last }) => {
                return Err(anyhow::anyhow!("[bob] unknown range through {last:?}"));
            }
            Ok(Fetch::End) => break,
            Err(e) => return Err(anyhow::anyhow!("[bob] fetch failed: {}", e)),
        }
    }
    Ok(received)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_line_number(true)
        .try_init()
        .ok();

    let track_name = unique_track_name();
    tracing::info!("[main] track = {}/{}", NAMESPACE, track_name);

    // 1. alice publishes group 0, then disconnects.
    publish_once(&track_name, "1st", object_payload).await?;
    // Let the relay finish tearing down alice's ingress so the single-writer
    // guard is cleared before the same track is published again.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 2. alice publishes the *same* group 0 again.
    publish_once(&track_name, "2nd", object_payload).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 3. bob fetches the whole of group 0. End object_id 0 means "entire group",
    // so the range is not clamped and every cached object is returned.
    let session = new_session().await?;
    let mut subscriber = session.subscriber();
    let received = run_fetch(
        &mut subscriber,
        &track_name,
        Location {
            group_id: GROUP_ID,
            object_id: 0,
        },
        Location {
            group_id: GROUP_ID,
            object_id: 0,
        },
    )
    .await?;

    let ids: Vec<(u64, u64)> = received.iter().map(|(g, o, _)| (*g, *o)).collect();
    let expected: Vec<(u64, u64)> = (0..OBJECTS_PER_GROUP).map(|o| (GROUP_ID, o)).collect();
    tracing::info!("[bob] received {} objects: {:?}", received.len(), received);

    // The relay must deduplicate by (Full Track Name, Group ID, Object ID):
    // publishing the same group 0 twice must not duplicate it.
    assert_eq!(
        ids,
        expected,
        "group 0 must contain exactly o0..o4 after being published twice; got {} objects: {:?}",
        received.len(),
        received
    );
    tracing::info!("[bob] OK: group 0 deduplicated to o0..o4");

    if let Err(error) = publish_once(&track_name, "conflict", |obj_id| {
        format!("alice:conflict:g{}:o{}", GROUP_ID, obj_id)
    })
    .await
    {
        tracing::info!("[alice:conflict] publish ended early (expected): {error:#}");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    expect_malformed_fetch(&track_name).await?;
    tracing::info!("[bob] OK: conflicting republish is rejected as a malformed track");

    let immutable_track = unique_track_name();
    publish_malformed_immutable_extensions(&immutable_track).await?;
    expect_malformed_fetch(&immutable_track).await?;
    tracing::info!("[bob] OK: malformed Immutable Extensions make the track malformed");
    Ok(())
}
