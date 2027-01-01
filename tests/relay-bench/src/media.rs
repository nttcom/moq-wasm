//! Publishers and subscribers of media-like tracks through the relay.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context as _;
use moqt::{
    TrackName, TrackNamespace,
    client::{Announcement, PublishTrackOptions, Session, TrackWriter},
    object::{
        DataReceiver, ExtensionHeaders, ObjectStatus, ReadError, StreamDataReceiver,
        StreamReceiveError, Subgroup, TrackData,
    },
    subscribe::SubscribeOption,
};
use tokio::{
    task::JoinSet,
    time::{Instant, interval_at, sleep},
};

use crate::{
    delivery::{Arrival, Delivery, TrackSpec},
    run::{ErrorKind, Run},
    scenario::{Scenario, Topology},
};

/// How long the objects of the window may still arrive after it.
const DRAIN: Duration = Duration::from_secs(5);

pub struct Outcome {
    pub measured: Duration,
    /// Objects published in the window.
    pub sent: u64,
    /// `sent` times the subscriptions of each track.
    pub expected: u64,
    pub subscriptions: u64,
    _load: Load,
}

/// The sessions and tasks of the run. Held until the report is printed: closing
/// a session cuts its streams, which would count as errors.
struct Load {
    _publishers: Vec<Publisher>,
    _subscribers: Vec<Subscriber>,
    _writing: JoinSet<()>,
}

struct Publisher {
    session: Arc<Session>,
    tracks: Vec<Arc<Track>>,
    writers: Vec<(TrackWriter, Arc<Track>)>,
    _announcement: Announcement,
}

type Tracks = Vec<Arc<Track>>;

/// One published track, as its publisher and its subscribers see it.
struct Track {
    spec: TrackSpec,
    namespace: Vec<String>,
    /// Objects published in the window.
    sent: AtomicU64,
    /// Subscriptions established to it.
    listeners: AtomicU64,
}

pub async fn run(run: Arc<Run>, scenario: &Scenario) -> anyhow::Result<Outcome> {
    let mut publishers = connect_publishers(&run, scenario).await?;
    let subscribers = join_subscribers(&run, scenario, &publishers).await?;

    let window = run.open_window();
    let mut writing = JoinSet::new();
    let count = publishers.len() as u32;
    for (index, publisher) in publishers.iter_mut().enumerate() {
        for (writer, track) in std::mem::take(&mut publisher.writers) {
            // Publishers are spread over the period, as unrelated senders are.
            let phase = period(&track.spec) * index as u32 / count;
            writing.spawn(publish(run.clone(), writer, track, phase));
        }
    }
    let measured = run.mark_window(window).await;

    let tracks = || publishers.iter().flat_map(|publisher| &publisher.tracks);
    let totals = || {
        let mut totals = (0, 0);
        for track in tracks() {
            let sent = track.sent.load(Ordering::Relaxed);
            totals.0 += sent;
            totals.1 += sent * track.listeners.load(Ordering::Relaxed);
        }
        totals
    };
    let deadline = Instant::now() + DRAIN;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(50)).await;
        if run.delivered.load(Ordering::Relaxed) >= totals().1 {
            break;
        }
    }
    let (sent_total, expected) = totals();
    let subscriptions = tracks()
        .map(|track| track.listeners.load(Ordering::Relaxed))
        .sum();
    Ok(Outcome {
        measured,
        sent: sent_total,
        expected,
        subscriptions,
        _load: Load {
            _publishers: publishers,
            _subscribers: subscribers,
            _writing: writing,
        },
    })
}

fn period(spec: &TrackSpec) -> Duration {
    Duration::from_secs(1) / spec.objects_per_sec
}

async fn connect_publishers(run: &Run, scenario: &Scenario) -> anyhow::Result<Vec<Publisher>> {
    let mut publishers = Vec::new();
    for index in 0..scenario.publishers {
        let session = connect(run).await?;
        let namespace = vec![
            "relay-bench".to_string(),
            std::process::id().to_string(),
            format!("p{index}"),
        ];
        let announcement = run
            .request(ErrorKind::Publish, session.announce(&namespace))
            .await?;
        let mut tracks = Vec::new();
        let mut writers = Vec::new();
        for spec in &scenario.tracks {
            let writer =
                session.publish_track(&namespace, spec.name, PublishTrackOptions::default());
            let track = Arc::new(Track {
                spec: *spec,
                namespace: namespace.clone(),
                sent: AtomicU64::new(0),
                listeners: AtomicU64::new(0),
            });
            writers.push((
                run.request(ErrorKind::Publish, writer).await?,
                track.clone(),
            ));
            tracks.push(track);
        }
        publishers.push(Publisher {
            session,
            tracks,
            writers,
            _announcement: announcement,
        });
    }
    Ok(publishers)
}

async fn connect(run: &Run) -> anyhow::Result<Arc<Session>> {
    let started = run.now_ns();
    let session = run
        .request(
            ErrorKind::Connect,
            Session::connect(&run.url, &Run::client_config()),
        )
        .await?;
    run.setup_us.record((run.now_ns() - started) / 1000);
    Ok(Arc::new(session))
}

#[derive(Default)]
struct Subscriber {
    sessions: Vec<Arc<Session>>,
    reading: JoinSet<()>,
}

/// Connects and subscribes `concurrency` subscribers at a time. One that fails
/// is counted and left out, so the rest of the load still runs.
async fn join_subscribers(
    run: &Arc<Run>,
    scenario: &Scenario,
    publishers: &[Publisher],
) -> anyhow::Result<Vec<Subscriber>> {
    let mut waiting: VecDeque<(Option<Arc<Session>>, Tracks)> = (0..scenario.subscribers)
        .map(|index| {
            let (session, from): (_, Vec<usize>) = match scenario.topology {
                Topology::Mesh => (
                    Some(publishers[index].session.clone()),
                    (0..publishers.len())
                        .filter(|&other| other != index)
                        .collect(),
                ),
                _ => (None, vec![index % publishers.len()]),
            };
            let wanted = from
                .into_iter()
                .flat_map(|publisher| publishers[publisher].tracks.iter().cloned())
                .collect();
            (session, wanted)
        })
        .collect();
    let mut joining = JoinSet::new();
    let mut joined = Vec::new();
    loop {
        while joining.len() < scenario.concurrency
            && let Some((session, wanted)) = waiting.pop_front()
        {
            joining.spawn(join(run.clone(), session, wanted));
        }
        let Some(subscriber) = joining.join_next().await else {
            return Ok(joined);
        };
        joined.push(subscriber.context("a joining task panicked")?);
    }
}

async fn join(run: Arc<Run>, session: Option<Arc<Session>>, wanted: Tracks) -> Subscriber {
    let mut subscriber = Subscriber::default();
    let session = match session {
        Some(session) => session,
        None => match connect(&run).await {
            Ok(session) => session,
            Err(_) => return subscriber,
        },
    };
    for track in wanted {
        let Ok(data) = subscribe(&run, &session, &track).await else {
            continue;
        };
        track.listeners.fetch_add(1, Ordering::Relaxed);
        subscriber
            .reading
            .spawn(read_track(run.clone(), data, track.spec));
    }
    subscriber.sessions.push(session);
    subscriber
}

async fn subscribe(run: &Run, session: &Session, track: &Track) -> anyhow::Result<DataReceiver> {
    // Read below `client::Subscription`, which reorders what it hands over.
    let mut subscriber = session.subscriber();
    let request = subscriber.subscribe(
        TrackNamespace::from_fields(&track.namespace),
        TrackName::from(track.spec.name),
        SubscribeOption::default(),
    );
    let subscription = run.request(ErrorKind::Subscribe, request).await?;
    let receiver = subscriber.accept_data_receiver(&subscription);
    run.request(ErrorKind::Subscribe, receiver).await
}

async fn read_track(run: Arc<Run>, mut data: DataReceiver, spec: TrackSpec) {
    let delivery = Arc::new(Mutex::new(Delivery::default()));
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            next = data.next() => match next {
                Ok(Some(TrackData::Subgroup(stream))) => {
                    streams.spawn(read_stream(run.clone(), stream, spec, delivery.clone()));
                }
                Ok(Some(TrackData::Datagram(object))) => {
                    arrived(&run, &spec, &delivery, &object.payload);
                }
                Ok(None) => return run.error(ErrorKind::Read, "the subscription ended"),
                Err(error) => return run.error(ErrorKind::Read, error),
            },
            Some(_) = streams.join_next() => {}
        }
    }
}

async fn read_stream(
    run: Arc<Run>,
    mut stream: StreamDataReceiver,
    spec: TrackSpec,
    delivery: Arc<Mutex<Delivery>>,
) {
    loop {
        match stream.receive().await {
            Ok(Some(Subgroup::Header(_))) => {}
            Ok(Some(Subgroup::Object(object))) => {
                // A status object, such as End of Group, carries no media.
                if object.status == ObjectStatus::Normal || !object.payload.is_empty() {
                    arrived(&run, &spec, &delivery, &object.payload);
                }
            }
            Ok(None) => return,
            Err(error @ StreamReceiveError::Closed(ReadError::Reset(_))) => {
                return run.error(ErrorKind::StreamReset, error);
            }
            Err(error) => return run.error(ErrorKind::Read, error),
        }
    }
}

fn arrived(run: &Run, spec: &TrackSpec, delivery: &Mutex<Delivery>, payload: &[u8]) {
    let now_ns = run.now_ns();
    let Some(&window) = run.window.get() else {
        return;
    };
    let arrival = delivery
        .lock()
        .expect("nothing panics while holding it")
        .receive(spec, window, payload);
    match arrival {
        Arrival::Delivered { sent_ns } => {
            run.latency_us.record(now_ns.saturating_sub(sent_ns) / 1000);
            run.bytes_delivered
                .fetch_add(payload.len() as u64, Ordering::Relaxed);
            run.delivered.fetch_add(1, Ordering::Relaxed);
        }
        Arrival::Duplicate => {
            run.duplicated.fetch_add(1, Ordering::Relaxed);
        }
        Arrival::Corrupt => {
            run.corrupt.fetch_add(1, Ordering::Relaxed);
        }
        Arrival::OutsideWindow => {}
    }
}

async fn publish(run: Arc<Run>, writer: TrackWriter, track: Arc<Track>, phase: Duration) {
    let spec = track.spec;
    let mut ticks = interval_at(Instant::now() + phase, period(&spec));
    for seq in 0..=u64::MAX {
        let scheduled = ticks.tick().await;
        let lag = scheduled.elapsed();
        let sent_ns = run.now_ns();
        if run
            .window
            .get()
            .is_some_and(|window| window.contains(sent_ns))
        {
            run.publish_lag_us.record(lag.as_micros() as u64);
            track.sent.fetch_add(1, Ordering::Relaxed);
        }
        let payload = spec.payload(seq, sent_ns);
        let written = writer.write(payload, spec.starts_group(seq), ExtensionHeaders::default());
        if let Err(error) = written.await {
            run.error(ErrorKind::Publish, format!("{error:#}"));
        }
    }
}
