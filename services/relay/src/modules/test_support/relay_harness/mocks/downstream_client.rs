use std::sync::Arc;

use moqt::fetch::{RangeStatus, UnknownRange};
use moqt::object::{DataStreamResetCode, DatagramDelivery, SubgroupPart};
use moqt::publish::PublishDoneCode;
use tokio::sync::mpsc;

use crate::modules::session::{
    data_sender::{
        DataSender, datagram_sender::DatagramSender, fetch_sender::FetchSender,
        stream_sender_factory::StreamSenderFactory,
    },
    publisher::{PublishNamespaceResponse, Publisher},
    subscription::DownstreamSubscription,
};

#[derive(Debug)]
pub(crate) enum Sent {
    Object(SubgroupPart),
    Datagram(moqt::object::Object),
    Reprioritized(moqt::object::StreamPriority),
    Closed,
    Reset(DataStreamResetCode),
}

struct WriteGate {
    at: moqt::object::Location,
    entered: tokio::sync::Semaphore,
    released: tokio::sync::Semaphore,
}

pub(crate) struct WriteGateController {
    gate: Arc<WriteGate>,
}

impl WriteGateController {
    pub(crate) async fn wait_until_entered(&self) {
        let permit = self
            .gate
            .entered
            .acquire()
            .await
            .expect("the write gate stays alive");
        permit.forget();
    }

    pub(crate) fn release(&self) {
        self.gate.released.add_permits(1);
    }
}

struct MockDataSender {
    sent: mpsc::UnboundedSender<Sent>,
    stall_writes: bool,
    withhold_acknowledgements: bool,
    write_gate: Option<Arc<WriteGate>>,
}

#[async_trait::async_trait]
impl DataSender for MockDataSender {
    async fn send_object(&mut self, object: SubgroupPart) -> anyhow::Result<()> {
        if self.stall_writes && !matches!(object, SubgroupPart::Header(_)) {
            std::future::pending::<()>().await
        }
        if let Some(gate) = &self.write_gate
            && let SubgroupPart::Object(written) = &object
            && written.location == gate.at
        {
            gate.entered.add_permits(1);
            gate.released
                .acquire()
                .await
                .expect("the write gate stays alive")
                .forget();
        }
        self.sent
            .send(Sent::Object(object))
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn set_priority(&mut self, priority: moqt::object::StreamPriority) -> anyhow::Result<()> {
        self.sent
            .send(Sent::Reprioritized(priority))
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        self.sent
            .send(Sent::Closed)
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn reset(&mut self, error_code: DataStreamResetCode) -> anyhow::Result<()> {
        self.sent
            .send(Sent::Reset(error_code))
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn acknowledged(&mut self) {
        if self.withhold_acknowledgements {
            std::future::pending::<()>().await
        }
    }
}

struct MockDatagramSender {
    sent: mpsc::UnboundedSender<Sent>,
    payload_limit: usize,
}

#[async_trait::async_trait]
impl DatagramSender for MockDatagramSender {
    async fn send(&mut self, object: moqt::object::Object) -> anyhow::Result<DatagramDelivery> {
        if object.payload.len() > self.payload_limit {
            return Ok(DatagramDelivery::TooLarge);
        }
        self.sent
            .send(Sent::Datagram(object))
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))?;
        Ok(DatagramDelivery::Sent)
    }
}

struct MockStreamSenderFactory {
    sent: mpsc::UnboundedSender<Sent>,
    priorities: mpsc::UnboundedSender<moqt::object::StreamPriority>,
    stall_opens: bool,
    stall_writes: bool,
    withhold_acknowledgements: bool,
    write_gate: Option<Arc<WriteGate>>,
}

#[async_trait::async_trait]
impl StreamSenderFactory for MockStreamSenderFactory {
    async fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> anyhow::Result<Box<dyn DataSender>> {
        self.priorities
            .send(priority)
            .map_err(|_| anyhow::anyhow!("test side dropped"))?;
        if self.stall_opens {
            std::future::pending::<()>().await;
        }
        Ok(Box::new(MockDataSender {
            sent: self.sent.clone(),
            stall_writes: self.stall_writes,
            withhold_acknowledgements: self.withhold_acknowledgements,
            write_gate: self.write_gate.clone(),
        }))
    }
}

#[derive(Debug)]
pub(crate) struct SentPublishDone {
    pub(crate) request_id: u64,
    pub(crate) status_code: PublishDoneCode,
    pub(crate) stream_count: u64,
}

#[derive(Clone)]
pub(crate) struct MockPublisher {
    sent: mpsc::UnboundedSender<Sent>,
    priorities: mpsc::UnboundedSender<moqt::object::StreamPriority>,
    publish_done: mpsc::UnboundedSender<SentPublishDone>,
    stall_opens: bool,
    stall_writes: bool,
    withhold_acknowledgements: bool,
    datagram_payload_limit: usize,
    write_gate: Option<Arc<WriteGate>>,
}

pub(crate) struct MockPublisherObservers {
    pub(crate) sent: mpsc::UnboundedReceiver<Sent>,
    pub(crate) priorities: mpsc::UnboundedReceiver<moqt::object::StreamPriority>,
    pub(crate) publish_done: mpsc::UnboundedReceiver<SentPublishDone>,
}

impl MockPublisher {
    pub(crate) fn channel() -> (Self, MockPublisherObservers) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (priorities_sender, priorities_receiver) = mpsc::unbounded_channel();
        let (publish_done_sender, publish_done_receiver) = mpsc::unbounded_channel();
        (
            Self {
                sent: sender,
                priorities: priorities_sender,
                publish_done: publish_done_sender,
                stall_opens: false,
                stall_writes: false,
                withhold_acknowledgements: false,
                datagram_payload_limit: usize::MAX,
                write_gate: None,
            },
            MockPublisherObservers {
                sent: receiver,
                priorities: priorities_receiver,
                publish_done: publish_done_receiver,
            },
        )
    }

    pub(crate) fn stalling_stream_opens(self) -> Self {
        Self {
            stall_opens: true,
            ..self
        }
    }

    pub(crate) fn stalling_writes(self) -> Self {
        Self {
            stall_writes: true,
            ..self
        }
    }

    pub(crate) fn withholding_acknowledgements(self) -> Self {
        Self {
            withhold_acknowledgements: true,
            ..self
        }
    }

    pub(crate) fn gating_write_at(
        mut self,
        at: moqt::object::Location,
    ) -> (Self, WriteGateController) {
        let gate = Arc::new(WriteGate {
            at,
            entered: tokio::sync::Semaphore::new(0),
            released: tokio::sync::Semaphore::new(0),
        });
        self.write_gate = Some(gate.clone());
        (self, WriteGateController { gate })
    }

    pub(crate) fn channel_taking_datagrams_up_to(limit: usize) -> (Self, MockPublisherObservers) {
        let (publisher, observers) = Self::channel();
        (
            Self {
                datagram_payload_limit: limit,
                ..publisher
            },
            observers,
        )
    }
}

#[async_trait::async_trait]
impl Publisher for MockPublisher {
    async fn send_publish_namespace(
        &self,
        _namespaces: moqt::TrackNamespace,
    ) -> anyhow::Result<PublishNamespaceResponse> {
        unreachable!("not used by the egress path under test")
    }

    async fn send_subscribed_namespace(
        &self,
        _namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<Option<PublishNamespaceResponse>> {
        unreachable!("not used by the egress path under test")
    }

    async fn send_publish_namespace_done(
        &self,
        _namespace: moqt::TrackNamespace,
    ) -> anyhow::Result<()> {
        unreachable!("not used by the egress path under test")
    }

    async fn send_publish(
        &self,
        _track_namespace: moqt::TrackNamespace,
        _track_name: moqt::TrackName,
        _content_exists: moqt::object::ContentExists,
        _track_properties: moqt::TrackProperties,
        _forward: bool,
    ) -> Result<DownstreamSubscription, moqt::RequestFailure> {
        unreachable!("not used by the egress path under test")
    }

    async fn send_publish_done(
        &self,
        subscription: &DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        _error_reason: String,
    ) -> anyhow::Result<()> {
        self.publish_done
            .send(SentPublishDone {
                request_id: subscription.request_id(),
                status_code,
                stream_count,
            })
            .map_err(|_| anyhow::anyhow!("test side dropped"))
    }

    fn new_stream_factory(
        &self,
        _downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory> {
        Box::new(MockStreamSenderFactory {
            sent: self.sent.clone(),
            priorities: self.priorities.clone(),
            stall_opens: self.stall_opens,
            stall_writes: self.stall_writes,
            withhold_acknowledgements: self.withhold_acknowledgements,
            write_gate: self.write_gate.clone(),
        })
    }

    fn new_datagram(
        &self,
        _downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn DatagramSender> {
        Box::new(MockDatagramSender {
            sent: self.sent.clone(),
            payload_limit: self.datagram_payload_limit,
        })
    }

    async fn new_fetch_sender(&self, _request_id: u64) -> anyhow::Result<Box<dyn FetchSender>> {
        unreachable!("not used by the egress path under test")
    }
}

#[derive(Debug)]
pub(crate) enum FetchSent {
    Object(moqt::object::Object),
    UnknownRange(moqt::object::Location, RangeStatus),
    Closed,
    Reset(DataStreamResetCode),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum UnknownRangeDraft {
    /// A range is marked unless it ends in the group of the previous object
    /// or marker (§11.4.4.2), which resets the response.
    Draft18,
    AnyRange,
}

pub(crate) struct MockFetchSender {
    sent: mpsc::UnboundedSender<FetchSent>,
    draft: UnknownRangeDraft,
    previous: std::sync::Mutex<Option<moqt::object::Location>>,
}

impl MockFetchSender {
    pub(crate) fn new(draft: UnknownRangeDraft) -> (Self, mpsc::UnboundedReceiver<FetchSent>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (
            Self {
                sent: sender,
                draft,
                previous: std::sync::Mutex::default(),
            },
            receiver,
        )
    }

    fn record(&self, sent: FetchSent) -> anyhow::Result<()> {
        self.sent
            .send(sent)
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }
}

#[async_trait::async_trait]
impl FetchSender for MockFetchSender {
    async fn send(&self, object: moqt::object::Object) -> anyhow::Result<()> {
        *self.previous.lock().unwrap() = Some(object.location);
        self.record(FetchSent::Object(object))
    }

    async fn omit(&self) {}

    async fn report_gap(
        &self,
        ranges: &[(moqt::object::Location, RangeStatus)],
    ) -> anyhow::Result<UnknownRange> {
        let &(last, _) = ranges.last().expect("a gap has a stretch");
        let previous = self.previous.lock().unwrap().replace(last);
        let marks = match self.draft {
            UnknownRangeDraft::Draft18 => {
                previous.is_none_or(|previous| previous.group_id != last.group_id)
            }
            UnknownRangeDraft::AnyRange => true,
        };
        if !marks {
            self.record(FetchSent::Reset(DataStreamResetCode::UnknownObjectStatus))?;
            return Ok(UnknownRange::Reset);
        }
        if let UnknownRangeDraft::Draft18 = self.draft {
            self.record(FetchSent::UnknownRange(last, RangeStatus::Unknown))?;
        } else {
            for &(last, status) in ranges {
                self.record(FetchSent::UnknownRange(last, status))?;
            }
        }
        Ok(UnknownRange::Marked)
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.sent
            .send(FetchSent::Closed)
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn reset(&self, error_code: DataStreamResetCode) -> anyhow::Result<()> {
        self.sent
            .send(FetchSent::Reset(error_code))
            .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
    }

    async fn cancel(&self) -> anyhow::Result<()> {
        self.reset(DataStreamResetCode::Cancelled).await
    }
}
