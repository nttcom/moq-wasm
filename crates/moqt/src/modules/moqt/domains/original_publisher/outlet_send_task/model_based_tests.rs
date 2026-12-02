//! Replays the traces of `track_writer_current`
//! (docs/architecture/moqt/models/track_writer.qnt) on an outlet's
//! `TrackWriter`, with the `ObjectNumbering` that places its objects, and
//! checks after every step that the writer and what the subscriber received
//! match the model's state.
//! `docs/architecture/moqt/models/mbt.sh` generates the traces and runs this.
//!
//! One model action is what one `OriginalPublisher::write` / `OriginalPublisher::write_group` does
//! to one outlet: `queue_sends` either leaves the group (Forward State 0) or
//! has the task `send` the placed object. The client publishes the track over
//! a transport that fails opening streams or writing objects on the model's
//! pick, and the server reads the streams as the subscriber.
//!
//! The writer's `first`, `next` and `pendingGap` are private to it; the test
//! compares `groups()` (`next - first`) and sees the gap on what arrives.

use std::{
    collections::BTreeSet,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use serde_json::Value;

use super::{
    super::{
        OutgoingObject,
        object_numbering::{GroupBoundary, ObjectNumbering},
    },
    Payload, send,
};
use crate::{
    Session, TrackWriter,
    modules::{
        test_support::{
            accept_publish, data_receiver, in_memory_draft18_sessions_wrapping,
            model_traces::{Trace, action, boolean, int, nondet, set, tag, traces, tuple, var},
            within,
        },
        transport::{
            application_protocol::NegotiatedProtocol,
            transport_addresses::TransportAddresses,
            transport_connection::{
                BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery,
                TransportClose, TransportConnection,
            },
            transport_send_stream::{TransportSendError, TransportSendStream},
            transport_stats::TransportStats,
        },
    },
    object::{DataReceiver, ObjectStatus, StreamDataReceiver, Subgroup, TrackData},
    publish::PublishOption,
};

/// The transport failures the next action meets.
#[derive(Debug, Default)]
struct Faults {
    open: AtomicBool,
    write: AtomicBool,
}

/// The client's transport: opening a unidirectional stream fails while
/// `faults.open` is set, and so does every send after a stream's header
/// while `faults.write` is set, as after STOP_SENDING.
#[derive(Debug)]
struct FaultyTransport {
    inner: BoxedConnection,
    faults: Arc<Faults>,
}

#[async_trait]
impl TransportConnection for FaultyTransport {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.open_bi().await
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner.try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.accept_bi().await
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        anyhow::ensure!(
            !self.faults.open.load(Ordering::SeqCst),
            "the model fails the open"
        );
        Ok(Box::new(FaultyStream {
            inner: self.inner.open_uni().await?,
            faults: self.faults.clone(),
            header_sent: false,
        }))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        self.inner.accept_uni().await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        self.inner.send_datagram(bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        self.inner.receive_datagram().await
    }

    fn stats(&self) -> TransportStats {
        self.inner.stats()
    }

    fn addresses(&self) -> TransportAddresses {
        self.inner.addresses()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        self.inner.negotiated_protocol()
    }
}

struct FaultyStream {
    inner: BoxedSendStream,
    faults: Arc<Faults>,
    header_sent: bool,
}

impl fmt::Debug for FaultyStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FaultyStream").finish_non_exhaustive()
    }
}

#[async_trait]
impl TransportSendStream for FaultyStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        if self.header_sent && self.faults.write.load(Ordering::SeqCst) {
            return Err(TransportSendError::Stopped { code: 0 });
        }
        self.header_sent = true;
        self.inner.send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        self.inner.close()
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        self.inner.reset(error_code).await
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner.set_priority(priority)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        self.inner.poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner.is_stopped()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Init,
    WriteWithin,
    WriteAt(u64),
    WriteGroup,
    ToggleForward,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Received {
    received: BTreeSet<u64>,
    announced: BTreeSet<u64>,
    gaps: BTreeSet<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct ModelState {
    action: Action,
    open_fails: bool,
    write_fails: bool,
    /// `numbered` as `ObjectNumbering::largest`.
    largest: Option<(u64, u64)>,
    forward: bool,
    /// `next - first`.
    groups: u64,
    group: Option<u64>,
    abandoned: Option<u64>,
    receiver: Received,
}

/// The objects the subscriber received: (group, Prior Group ID Gap values)
/// of each Normal object.
type Arrivals = Arc<Mutex<Vec<(u64, Vec<u64>)>>>;

struct Driver {
    _client: Session,
    _server: Session,
    faults: Arc<Faults>,
    numbering: ObjectNumbering,
    writer: TrackWriter,
    forward: bool,
    arrivals: Arrivals,
}

impl Driver {
    async fn new() -> Self {
        let faults = Arc::new(Faults::default());
        let inner_faults = faults.clone();
        let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
            Box::new(FaultyTransport {
                inner,
                faults: inner_faults,
            })
        })
        .await;
        let publisher = client.publisher();
        let (published, accepted) = within(async {
            tokio::join!(
                publisher.publish("ns".into(), "track".into(), PublishOption::default()),
                accept_publish(&server)
            )
        })
        .await;
        // The outlet's writer starts at group 0 (original_publisher.rs `outlet_send_task`).
        let writer = TrackWriter::new(publisher.create_stream(&published.unwrap()), 0);
        let arrivals = Arrivals::default();
        tokio::spawn(collect(
            data_receiver(&server, &accepted).await,
            arrivals.clone(),
        ));
        Self {
            _client: client,
            _server: server,
            faults,
            numbering: ObjectNumbering::new(0),
            writer,
            forward: true,
            arrivals,
        }
    }

    async fn step(&mut self, model: &ModelState) {
        let (boundary, payload) = match model.action {
            Action::Init => return,
            Action::ToggleForward => {
                self.forward = !self.forward;
                return;
            }
            Action::WriteWithin => (GroupBoundary::Within, PayloadKind::Object),
            Action::WriteAt(group_id) => (GroupBoundary::At(group_id), PayloadKind::Object),
            Action::WriteGroup => (GroupBoundary::Next, PayloadKind::Group),
        };
        let placement = self
            .numbering
            .place(boundary)
            .unwrap()
            .expect("the model writes within a group only once one is open");
        if !self.forward {
            self.writer.abandon_group();
            return;
        }
        let payload = match payload {
            PayloadKind::Object => {
                Payload::Object(OutgoingObject::plain(boundary, Bytes::from_static(b"o")))
            }
            PayloadKind::Group => Payload::Group(Bytes::from_static(b"g")),
        };
        self.faults.open.store(model.open_fails, Ordering::SeqCst);
        self.faults.write.store(model.write_fails, Ordering::SeqCst);
        // The outlet task only logs a failed send.
        let _ = send(&mut self.writer, placement, payload).await;
        self.faults.open.store(false, Ordering::SeqCst);
        self.faults.write.store(false, Ordering::SeqCst);
    }

    /// What the subscriber received once the sent bytes arrived.
    async fn received(&self) -> Received {
        // The clock is paused: it moves only once every task is idle.
        tokio::time::sleep(Duration::from_millis(1)).await;
        let mut received = Received::default();
        for (group_id, gaps) in self.arrivals.lock().unwrap().iter() {
            received.received.insert(*group_id);
            for gap in gaps {
                received.gaps.insert((*group_id, *gap));
                received.announced.extend(group_id - gap..*group_id);
            }
        }
        received
    }

    async fn check(&self, model: &ModelState) {
        assert_eq!(
            self.numbering
                .largest()
                .map(|largest| (largest.group_id, largest.object_id)),
            model.largest,
            "the numbering's largest object"
        );
        assert_eq!(self.forward, model.forward, "the Forward State");
        assert_eq!(self.writer.groups(), model.groups, "the writer's groups");
        assert_eq!(
            self.writer.current_group_id(),
            model.group,
            "the writer's open group"
        );
        assert_eq!(
            self.writer.abandoned_group_id(),
            model.abandoned,
            "the writer's abandoned group"
        );
        assert_eq!(self.received().await, model.receiver, "what was received");
    }
}

enum PayloadKind {
    Object,
    Group,
}

async fn collect(mut receiver: DataReceiver, arrivals: Arrivals) {
    while let Ok(Some(data)) = receiver.next().await {
        let TrackData::Subgroup(stream) = data else {
            panic!("the writer sends no datagram");
        };
        tokio::spawn(collect_stream(stream, arrivals.clone()));
    }
}

async fn collect_stream(mut stream: StreamDataReceiver, arrivals: Arrivals) {
    while let Ok(Some(part)) = stream.receive().await {
        if let Subgroup::Object(object) = part
            && object.status == ObjectStatus::Normal
        {
            arrivals.lock().unwrap().push((
                object.location.group_id,
                object.extension_headers.prior_group_id_gap(),
            ));
        }
    }
}

fn uint(value: &Value) -> u64 {
    u64::try_from(int(value)).unwrap()
}

fn picked(state: &Value, name: &str) -> bool {
    nondet(state, name).is_some_and(boolean)
}

fn slot(value: &Value) -> Option<u64> {
    match tag(value) {
        "NoGroup" => None,
        "Group" => Some(uint(&value["value"])),
        other => panic!("unknown Slot {other}"),
    }
}

fn uints(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

fn model_state(state: &Value) -> ModelState {
    let action = match action(state) {
        "init" => Action::Init,
        "writeWithin" => Action::WriteWithin,
        "writeAt" => Action::WriteAt(uint(nondet(state, "g").unwrap())),
        "writeGroup" => Action::WriteGroup,
        "toggleForward" => Action::ToggleForward,
        other => panic!("unknown action {other}"),
    };
    let numbered = var(state, "numbered");
    let writer = var(state, "writer");
    let receiver = var(state, "receiver");
    ModelState {
        action,
        open_fails: picked(state, "openFails"),
        write_fails: picked(state, "writeFails"),
        largest: match tag(numbered) {
            "NoObject" => None,
            "Largest" => {
                let pair = tuple(&numbered["value"]);
                Some((uint(&pair[0]), uint(&pair[1])))
            }
            other => panic!("unknown Numbered {other}"),
        },
        forward: boolean(var(state, "forward")),
        groups: uint(&writer["next"]) - uint(&writer["first"]),
        group: slot(&writer["group"]),
        abandoned: slot(&writer["abandoned"]),
        receiver: Received {
            received: uints(&receiver["received"]),
            announced: uints(&receiver["announced"]),
            gaps: set(&receiver["gaps"])
                .iter()
                .map(|pair| (uint(&tuple(pair)[0]), uint(&tuple(pair)[1])))
                .collect(),
        },
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    driver.check(&states[0]).await;
    for (index, state) in states.iter().enumerate().skip(1) {
        // Identifies the trace file and step of a failing assertion.
        eprintln!(
            "{} step {index}: {:?} open fails {} write fails {}",
            trace.path.display(),
            state.action,
            state.open_fails,
            state.write_fails
        );
        driver.step(state).await;
        driver.check(state).await;
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
