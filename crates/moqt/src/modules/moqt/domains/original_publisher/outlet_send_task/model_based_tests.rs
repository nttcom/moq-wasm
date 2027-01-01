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
use quint_replay::{Step, replay_all};
use serde::Deserialize;

use super::{
    super::object_numbering::{GroupBoundary, ObjectNumbering},
    send,
};
use crate::{
    Session, TrackNamespace, TrackWriter,
    modules::{
        test_support::{
            accept_publish, connection_wrapper::ConnectionWrapper, data_receiver,
            in_memory_draft18_sessions_wrapping, within,
        },
        transport::{
            transport_connection::{BoxedConnection, BoxedSendStream},
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::{
        DataReceiver, ExtensionHeaders, ForwardingPreference, Object, ObjectStatus,
        StreamDataReceiver, Subgroup, TrackData,
    },
    publish::PublishOption,
};

#[derive(Debug, Default)]
struct Faults {
    open: AtomicBool,
    write: AtomicBool,
}

#[derive(Debug)]
struct FaultyTransport {
    inner: BoxedConnection,
    faults: Arc<Faults>,
}

#[async_trait]
impl ConnectionWrapper for FaultyTransport {
    fn inner(&self) -> &BoxedConnection {
        &self.inner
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
            return Err(TransportSendError::Stopped { code: Some(0) });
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

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
struct Received {
    received: BTreeSet<u64>,
    announced: BTreeSet<u64>,
    gaps: BTreeSet<(u64, u64)>,
}

/// The model's largest object in the numbering.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Numbered {
    NoObject,
    Largest((u64, u64)),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Slot {
    NoGroup,
    Group(u64),
}

impl Slot {
    fn group_id(self) -> Option<u64> {
        match self {
            Slot::NoGroup => None,
            Slot::Group(group_id) => Some(group_id),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelWriter {
    first: u64,
    next: u64,
    group: Slot,
    abandoned: Slot,
}

#[derive(Debug, Deserialize)]
struct ModelState {
    numbered: Numbered,
    closed: bool,
    forward: bool,
    writer: ModelWriter,
    receiver: Received,
}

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

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, _steps: &[Step<ModelState>]) -> Self {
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
                publisher.publish(
                    TrackNamespace::from(["ns"]),
                    "track".into(),
                    PublishOption::default()
                ),
                accept_publish(&server)
            )
        })
        .await;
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

    async fn step(&mut self, _before: &ModelState, step: &Step<ModelState>) {
        let (boundary, payload) = match step.action.as_str() {
            "endGroup" => {
                self.numbering.end_group();
                if self.forward {
                    let _ = self.writer.end_group().await;
                }
                return;
            }
            "toggleForward" => {
                self.forward = !self.forward;
                return;
            }
            "writeWithin" => (GroupBoundary::Within, PayloadKind::Object),
            "writeAt" => (GroupBoundary::At(step.pick("g")), PayloadKind::Object),
            "writeGroup" => (GroupBoundary::Next, PayloadKind::Group),
            other => panic!("unknown action {other}"),
        };
        let placement = self.numbering.place(boundary).unwrap();
        if step.action == "writeGroup" {
            self.numbering.end_group();
        }
        let Some(placement) = placement else {
            assert_eq!(step.action, "writeWithin");
            return;
        };
        if !self.forward {
            self.writer.leave_group(placement.location.group_id).await;
            return;
        }
        let (payload, end_group) = match payload {
            PayloadKind::Object => (Bytes::from_static(b"o"), false),
            PayloadKind::Group => (Bytes::from_static(b"g"), true),
        };
        let object = Object {
            location: placement.location,
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::default(),
            payload,
            ends_group: false,
        };
        self.faults
            .open
            .store(step.pick("openFails"), Ordering::SeqCst);
        self.faults
            .write
            .store(step.pick("writeFails"), Ordering::SeqCst);
        let _ = send(&mut self.writer, placement, object, end_group).await;
        self.faults.open.store(false, Ordering::SeqCst);
        self.faults.write.store(false, Ordering::SeqCst);
    }

    async fn check(&mut self, model: &ModelState) {
        let largest = match model.numbered {
            Numbered::NoObject => None,
            Numbered::Largest(largest) => Some(largest),
        };
        assert_eq!(
            self.numbering
                .largest()
                .map(|largest| (largest.group_id, largest.object_id)),
            largest,
            "the numbering's largest object"
        );
        assert_eq!(
            self.numbering.is_closed(),
            model.closed,
            "the numbering's open group"
        );
        assert_eq!(self.forward, model.forward, "the Forward State");
        assert_eq!(
            self.writer.groups(),
            model.writer.next - model.writer.first,
            "the writer's groups"
        );
        assert_eq!(
            self.writer.current_group_id(),
            model.writer.group.group_id(),
            "the writer's open group"
        );
        assert_eq!(
            self.writer.abandoned_group_id(),
            model.writer.abandoned.group_id(),
            "the writer's abandoned group"
        );
        assert_eq!(self.received().await, model.receiver, "what was received");
    }
}

impl Driver {
    async fn received(&self) -> Received {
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

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
