use std::sync::Arc;

use futures::future::BoxFuture;
use moqt::fetch::UnknownRange;
use moqt::object::{
    DataStreamResetCode, DatagramDelivery, ObjectStatus, SubgroupPart, UnencodableObject,
};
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

pub(crate) const DRAFT14_VARINT_LIMIT: u64 = 1 << 62;

/// The draft whose encoding limits a mocked subscriber applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubscriberDraft {
    Draft14,
    Draft18,
}

impl SubscriberDraft {
    fn refuse_part(self, part: &SubgroupPart) -> anyhow::Result<()> {
        match (self, part) {
            (Self::Draft14, SubgroupPart::Header(start)) => {
                refuse_location_as_draft14(start.group_id, 0)?;
                refuse_subgroup_id_as_draft14(start.subgroup_id)
            }
            (Self::Draft18, SubgroupPart::Header(_)) | (_, SubgroupPart::Payload { .. }) => Ok(()),
            (_, SubgroupPart::Object(object) | SubgroupPart::ObjectStart { object, .. }) => {
                self.refuse_object(object)
            }
        }
    }

    fn refuse_object(self, object: &moqt::object::Object) -> anyhow::Result<()> {
        match self {
            Self::Draft14 => refuse_object_as_draft14(object),
            Self::Draft18 if object.status == ObjectStatus::DoesNotExist => {
                Err(UnencodableObject::DoesNotExistStatus.into())
            }
            Self::Draft18 => Ok(()),
        }
    }
}

fn refuse_object_as_draft14(object: &moqt::object::Object) -> anyhow::Result<()> {
    refuse_location_as_draft14(object.location.group_id, object.location.object_id)?;
    object.extension_headers.encode()?;
    Ok(())
}

fn refuse_subgroup_id_as_draft14(subgroup_id: u64) -> anyhow::Result<()> {
    if subgroup_id >= DRAFT14_VARINT_LIMIT {
        return Err(UnencodableObject::SubgroupId { subgroup_id }.into());
    }
    Ok(())
}

fn refuse_location_as_draft14(group_id: u64, object_id: u64) -> anyhow::Result<()> {
    if group_id >= DRAFT14_VARINT_LIMIT || object_id >= DRAFT14_VARINT_LIMIT {
        return Err(UnencodableObject::Location {
            group_id,
            object_id,
        }
        .into());
    }
    Ok(())
}

struct WriteGate {
    /// The object whose write is gated; `None` gates the start and the payload
    /// pieces of arriving objects.
    at: Option<moqt::object::Location>,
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
    write_credit: Option<Arc<tokio::sync::Semaphore>>,
    withhold_acknowledgements: bool,
    encodes_as: Option<SubscriberDraft>,
    write_gate: Option<Arc<WriteGate>>,
}

impl DataSender for MockDataSender {
    fn send_object(&mut self, object: SubgroupPart) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if self.stall_writes && !matches!(object, SubgroupPart::Header(_)) {
                std::future::pending::<()>().await
            }
            if let Some(credit) = &self.write_credit
                && !matches!(object, SubgroupPart::Header(_))
            {
                credit
                    .acquire()
                    .await
                    .expect("the write credit stays alive")
                    .forget();
            }
            if let Some(gate) = &self.write_gate
                && match &object {
                    SubgroupPart::Object(written) => gate.at == Some(written.location),
                    SubgroupPart::ObjectStart { .. } | SubgroupPart::Payload { .. } => {
                        gate.at.is_none()
                    }
                    SubgroupPart::Header(_) => false,
                }
            {
                gate.entered.add_permits(1);
                gate.released
                    .acquire()
                    .await
                    .expect("the write gate stays alive")
                    .forget();
            }
            if let Some(draft) = self.encodes_as {
                draft.refuse_part(&object)?;
            }
            self.sent
                .send(Sent::Object(object))
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn set_priority(
        &mut self,
        priority: moqt::object::StreamPriority,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.sent
                .send(Sent::Reprioritized(priority))
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn close(&mut self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.sent
                .send(Sent::Closed)
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn reset(&mut self, error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.sent
                .send(Sent::Reset(error_code))
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn acknowledged(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.withhold_acknowledgements {
                std::future::pending::<()>().await
            }
        })
    }
}

struct MockDatagramSender {
    sent: mpsc::UnboundedSender<Sent>,
    payload_limit: usize,
    encodes_as: Option<SubscriberDraft>,
}

impl DatagramSender for MockDatagramSender {
    fn send(
        &mut self,
        object: moqt::object::Object,
    ) -> BoxFuture<'_, anyhow::Result<DatagramDelivery>> {
        Box::pin(async move {
            if let Some(draft) = self.encodes_as {
                draft.refuse_object(&object)?;
            }
            if object.payload.len() > self.payload_limit {
                return Ok(DatagramDelivery::TooLarge);
            }
            self.sent
                .send(Sent::Datagram(object))
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))?;
            Ok(DatagramDelivery::Sent)
        })
    }
}

struct MockStreamSenderFactory {
    sent: mpsc::UnboundedSender<Sent>,
    priorities: mpsc::UnboundedSender<moqt::object::StreamPriority>,
    open_credit: Option<Arc<tokio::sync::Semaphore>>,
    opens_queued: bool,
    stall_writes: bool,
    write_credit: Option<Arc<tokio::sync::Semaphore>>,
    withhold_acknowledgements: bool,
    encodes_as: Option<SubscriberDraft>,
    write_gate: Option<Arc<WriteGate>>,
}

impl StreamSenderFactory for MockStreamSenderFactory {
    fn next(
        &self,
        priority: moqt::object::StreamPriority,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn DataSender>>> {
        Box::pin(async move {
            self.priorities
                .send(priority)
                .map_err(|_| anyhow::anyhow!("test side dropped"))?;
            if let Some(credit) = &self.open_credit {
                credit.acquire().await?.forget();
            }
            Ok(Box::new(MockDataSender {
                sent: self.sent.clone(),
                stall_writes: self.stall_writes,
                write_credit: self.write_credit.clone(),
                withhold_acknowledgements: self.withhold_acknowledgements,
                encodes_as: self.encodes_as,
                write_gate: self.write_gate.clone(),
            }) as Box<dyn DataSender>)
        })
    }

    fn out_of_credit(&self) -> BoxFuture<'_, ()> {
        // An open takes a permit at once while there is one, so one that waits
        // with permits left waits for something else.
        let lacks_credit = self
            .open_credit
            .as_ref()
            .is_none_or(|credit| credit.available_permits() == 0);
        Box::pin(async move {
            if !lacks_credit || self.opens_queued {
                std::future::pending::<()>().await;
            }
        })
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
    open_credit: Option<Arc<tokio::sync::Semaphore>>,
    opens_queued: bool,
    stall_writes: bool,
    write_credit: Option<Arc<tokio::sync::Semaphore>>,
    withhold_acknowledgements: bool,
    mixes_forwarding_preferences: bool,
    datagram_payload_limit: usize,
    encodes_as: Option<SubscriberDraft>,
    write_gate: Option<Arc<WriteGate>>,
}

pub(crate) struct MockPublisherObservers {
    pub(crate) sent: mpsc::UnboundedReceiver<Sent>,
    pub(crate) priorities: mpsc::UnboundedReceiver<moqt::object::StreamPriority>,
    pub(crate) publish_done: mpsc::UnboundedReceiver<SentPublishDone>,
}

impl MockPublisher {
    pub(crate) fn channel() -> (Self, MockPublisherObservers) {
        Self::channel_mixing(true)
    }

    pub(crate) fn channel_mixing(
        mixes_forwarding_preferences: bool,
    ) -> (Self, MockPublisherObservers) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (priorities_sender, priorities_receiver) = mpsc::unbounded_channel();
        let (publish_done_sender, publish_done_receiver) = mpsc::unbounded_channel();
        (
            Self {
                sent: sender,
                priorities: priorities_sender,
                publish_done: publish_done_sender,
                open_credit: None,
                opens_queued: false,
                stall_writes: false,
                write_credit: None,
                withhold_acknowledgements: false,
                mixes_forwarding_preferences,
                datagram_payload_limit: usize::MAX,
                encodes_as: None,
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
        self.opening_on_credit(Arc::new(tokio::sync::Semaphore::new(0)))
    }

    /// Stream opens wait behind other opens while the subscriber's credit
    /// is not used up.
    pub(crate) fn queueing_stream_opens(self) -> Self {
        Self {
            opens_queued: true,
            ..self.stalling_stream_opens()
        }
    }

    /// Each stream open takes one permit of `credit`.
    pub(crate) fn opening_on_credit(self, credit: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            open_credit: Some(credit),
            ..self
        }
    }

    pub(crate) fn stalling_writes(self) -> Self {
        Self {
            stall_writes: true,
            ..self
        }
    }

    /// Each write after a stream header takes one permit of `credit`.
    pub(crate) fn writing_on_credit(self, credit: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            write_credit: Some(credit),
            ..self
        }
    }

    pub(crate) fn withholding_acknowledgements(self) -> Self {
        Self {
            withhold_acknowledgements: true,
            ..self
        }
    }

    pub(crate) fn encoding_as(self, draft: SubscriberDraft) -> Self {
        Self {
            encodes_as: Some(draft),
            ..self
        }
    }

    pub(crate) fn gating_write_at(self, at: moqt::object::Location) -> (Self, WriteGateController) {
        self.gating(Some(at))
    }

    pub(crate) fn gating_arriving_writes(self) -> (Self, WriteGateController) {
        self.gating(None)
    }

    fn gating(mut self, at: Option<moqt::object::Location>) -> (Self, WriteGateController) {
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

impl Publisher for MockPublisher {
    fn send_publish_namespace(
        &self,
        _namespaces: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<PublishNamespaceResponse>> {
        Box::pin(async move { unreachable!("not used by the egress path under test") })
    }

    fn send_subscribed_namespace(
        &self,
        _namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<Option<PublishNamespaceResponse>>> {
        Box::pin(async move { unreachable!("not used by the egress path under test") })
    }

    fn send_publish_namespace_done(
        &self,
        _namespace: moqt::TrackNamespace,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { unreachable!("not used by the egress path under test") })
    }

    fn send_publish(
        &self,
        _track_namespace: moqt::TrackNamespace,
        _track_name: moqt::TrackName,
        _content_exists: moqt::object::ContentExists,
        _track_properties: moqt::TrackProperties,
        _forward: bool,
    ) -> BoxFuture<'_, Result<DownstreamSubscription, moqt::RequestFailure>> {
        Box::pin(async move { unreachable!("not used by the egress path under test") })
    }

    fn send_publish_done<'a>(
        &'a self,
        subscription: &'a DownstreamSubscription,
        status_code: PublishDoneCode,
        stream_count: u64,
        _error_reason: String,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.publish_done
                .send(SentPublishDone {
                    request_id: subscription.request_id(),
                    status_code,
                    stream_count,
                })
                .map_err(|_| anyhow::anyhow!("test side dropped"))
        })
    }

    fn mixes_forwarding_preferences(&self) -> bool {
        self.mixes_forwarding_preferences
    }

    fn new_stream_factory(
        &self,
        _downstream_subscription: &DownstreamSubscription,
    ) -> Box<dyn StreamSenderFactory> {
        Box::new(MockStreamSenderFactory {
            sent: self.sent.clone(),
            priorities: self.priorities.clone(),
            open_credit: self.open_credit.clone(),
            opens_queued: self.opens_queued,
            stall_writes: self.stall_writes,
            write_credit: self.write_credit.clone(),
            withhold_acknowledgements: self.withhold_acknowledgements,
            encodes_as: self.encodes_as,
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
            encodes_as: self.encodes_as,
        })
    }

    fn new_fetch_sender(
        &self,
        _request_id: u64,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn FetchSender>>> {
        Box::pin(async move { unreachable!("not used by the egress path under test") })
    }
}

#[derive(Debug)]
pub(crate) enum FetchSent {
    Object(moqt::object::Object),
    UnknownRange(moqt::object::Location),
    Closed,
    Reset(DataStreamResetCode),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum UnknownRangeDraft {
    /// No End of Unknown Range: every range resets the response. An object
    /// with a value of 2^62 or more fails to send.
    Draft14,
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

impl FetchSender for MockFetchSender {
    fn send(&self, object: moqt::object::Object) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if let UnknownRangeDraft::Draft14 = self.draft {
                refuse_object_as_draft14(&object)?;
            }
            *self.previous.lock().unwrap() = Some(object.location);
            self.record(FetchSent::Object(object))
        })
    }

    fn report_unknown_range(
        &self,
        last: moqt::object::Location,
    ) -> BoxFuture<'_, anyhow::Result<UnknownRange>> {
        Box::pin(async move {
            let previous = self.previous.lock().unwrap().replace(last);
            let marks = match self.draft {
                UnknownRangeDraft::Draft14 => false,
                UnknownRangeDraft::Draft18 => {
                    previous.is_none_or(|previous| previous.group_id != last.group_id)
                }
                UnknownRangeDraft::AnyRange => true,
            };
            if !marks {
                self.record(FetchSent::Reset(DataStreamResetCode::UnknownObjectStatus))?;
                return Ok(UnknownRange::Reset);
            }
            self.record(FetchSent::UnknownRange(last))?;
            Ok(UnknownRange::Marked)
        })
    }

    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.sent
                .send(FetchSent::Closed)
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn reset(&self, error_code: DataStreamResetCode) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.sent
                .send(FetchSent::Reset(error_code))
                .map_err(|_| anyhow::anyhow!("subscriber side dropped"))
        })
    }

    fn cancel(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.reset(DataStreamResetCode::Cancelled)
    }
}
