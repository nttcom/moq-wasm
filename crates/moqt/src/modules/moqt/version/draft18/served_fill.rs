//! The fill fetch streams a publisher serves (draft-23 §3.4): what a
//! FILL_PARAMETERS asks for, and the fills open on each subscription.

use std::{
    collections::HashMap,
    mem,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::Notify;

use super::{
    ControlChannel, RequestStream, Requests, cancelled, messages,
    parameters::{LocationFilter, Parameter},
    request_streams::TOO_MANY_FILTER_RANGES,
};
use crate::modules::executor;
use crate::modules::moqt::{
    control_plane::{
        control_messages::messages::parameters::{
            filter_type::FilterType,
            group_order::GroupOrder,
            location::Location,
            range_filter::{RangeFilterUpdate, RangeFilters},
        },
        control_messages::messages::subscribe_update::SubscribeUpdate,
        enums::RequestId,
        error_codes::{PublishDoneCode, RequestErrorCode},
    },
    data_plane::{stream::stream_sender::StreamSender, stream_priority::FETCH_TRANSPORT_PRIORITY},
    domains::{connection::Connection, fetch_range},
    runtime::tasks::publish_done_expiry_task::PUBLISH_DONE_GRACE_PERIOD,
};
use crate::modules::transport::transport_send_stream::TransportSendError;

/// How many fills of one subscription may be open at once; an update asking
/// for one more is refused with EXCESSIVE_LOAD (§9.19.15).
pub(super) const MAX_OPEN_FILLS: usize = 4;

/// While PUBLISH_DONE waits, a fill that writes nothing for this long is reset.
const FILL_STALL_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    PUBLISH_DONE_GRACE_PERIOD
};

/// A PUBLISH_DONE still to be written.
pub(super) struct PublishDone {
    pub(super) request_id: RequestId,
    pub(super) code: PublishDoneCode,
    pub(super) stream_count: u64,
    pub(super) reason: String,
}

/// The fill a SUBSCRIBE or REQUEST_UPDATE asks its publisher for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    /// The Request ID of the message that asked: `Publisher::create_fetch_stream`
    /// with it opens the fill fetch stream.
    pub request_id: u64,
    /// The Start and End Location in the encoding of a Standalone FETCH: an
    /// End Location with Object ID 0 takes its whole Group, any other ends
    /// before that object.
    pub start_location: Location,
    pub end_location: Location,
    pub subscriber_priority: u8,
    /// `Publisher` leaves the order to the track's preference.
    pub group_order: GroupOrder,
    pub fill_timeout: Option<Duration>,
    /// The subscription's Range Filters, with those of FILL_PARAMETERS in
    /// their place. The application applies them.
    pub range_filters: RangeFilters,
}

/// A received FILL_PARAMETERS (§9.19.15). An omitted parameter takes the
/// value it has for the subscription.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FillRequest {
    filter: Option<LocationFilter>,
    subscriber_priority: Option<u8>,
    group_order: Option<GroupOrder>,
    fill_timeout: Option<u64>,
    range_filters: RangeFilterUpdate,
}

impl FillRequest {
    /// Of the parameters inside FILL_PARAMETERS, the Range Filters apart.
    pub(super) fn new(inner: Vec<Parameter>, range_filters: RangeFilterUpdate) -> Self {
        let mut request = Self {
            range_filters,
            ..Self::default()
        };
        for parameter in inner {
            match parameter {
                Parameter::LocationFilter(filter) => request.filter = Some(filter),
                Parameter::SubscriberPriority(priority) => {
                    request.subscriber_priority = Some(priority)
                }
                Parameter::GroupOrder(order) => request.group_order = Some(order),
                Parameter::FillTimeout(timeout) => request.fill_timeout = Some(timeout),
                _ => {}
            }
        }
        request
    }

    /// The filters of the fill of a subscription with `subscribed`.
    pub(super) fn range_filters(&self, subscribed: &RangeFilters) -> RangeFilters {
        let mut filters = subscribed.clone();
        filters.apply(self.range_filters.clone());
        filters
    }
}

/// What a fill inherits from its subscription.
#[derive(Debug, Clone, Copy)]
pub(super) struct FillDefaults {
    pub(super) filter: FilterType,
    pub(super) group_order: GroupOrder,
}

impl FillDefaults {
    pub(super) fn pending(
        &self,
        request: FillRequest,
        subscriber_priority: u8,
        range_filters: &RangeFilters,
        claim: Arc<FillClaim>,
    ) -> PendingFill {
        let filter = request.filter.unwrap_or_else(|| {
            LocationFilter::try_from(self.filter)
                .expect("a received filter never ends before its start")
        });
        PendingFill {
            filter,
            range_filters: request.range_filters(range_filters),
            subscriber_priority: request.subscriber_priority.unwrap_or(subscriber_priority),
            group_order: request.group_order.unwrap_or(self.group_order),
            fill_timeout: request.fill_timeout,
            claim,
        }
    }
}

/// A fill admitted on its subscription, whose range waits for the track's
/// Largest Object.
#[derive(Debug, Clone)]
pub(crate) struct PendingFill {
    range_filters: RangeFilters,
    filter: LocationFilter,
    subscriber_priority: u8,
    group_order: GroupOrder,
    fill_timeout: Option<u64>,
    claim: Arc<FillClaim>,
}

impl PendingFill {
    /// Hands the fill out. An empty range, which opens no stream, frees the
    /// fill's place instead.
    pub(crate) fn resolve(&self, request_id: u64, largest: Option<Location>) -> Option<Fill> {
        let Some((start_location, end_location)) =
            largest.and_then(|largest| fill_range(self.filter, largest))
        else {
            self.claim.abandon();
            return None;
        };
        self.claim.handed_out.store(true, Ordering::Release);
        Some(Fill {
            request_id,
            start_location,
            end_location,
            subscriber_priority: self.subscriber_priority,
            group_order: self.group_order,
            fill_timeout: self.fill_timeout.map(Duration::from_millis),
            range_filters: self.range_filters.clone(),
        })
    }
}

/// §3.4: the filter is evaluated as for a FETCH, so the range never extends
/// beyond Largest Object. `None` for an empty range.
fn fill_range(filter: LocationFilter, largest: Location) -> Option<(Location, Location)> {
    let filter = match filter {
        LocationFilter::RelativeStart(0) | LocationFilter::NextObject => return None,
        // {Largest Object.Group + 1 - StartGroup, 0} (§9.19.9).
        LocationFilter::RelativeStart(groups) => LocationFilter::AbsoluteStart(Location {
            group_id: largest.group_id.saturating_sub(groups - 1),
            object_id: 0,
        }),
        absolute => absolute,
    };
    let (start, requested_end) =
        messages::fetch_range(filter).expect("an absolute filter has a range");
    let end = fetch_range::resolve_fetch_range(start, requested_end, Some(largest)).ok()?;
    Some((start, end))
}

#[derive(Debug)]
pub(super) struct ServedFill {
    subscription_id: RequestId,
    response: Option<Arc<StreamSender>>,
    /// Set once the application can no longer take the fill.
    abandoned: Arc<AtomicBool>,
    /// Set once the application was given the fill: its range is not empty.
    handed_out: Arc<AtomicBool>,
}

/// What a `PendingFill` holds of its fill's place. Dropped with its last clone
/// before the fill was handed out, it frees the place. It takes no lock, as a
/// handler can be dropped while the request registry is locked.
#[derive(Debug)]
pub(super) struct FillClaim {
    abandoned: Arc<AtomicBool>,
    handed_out: Arc<AtomicBool>,
    fills_ended: Arc<Notify>,
}

impl FillClaim {
    fn abandon(&self) {
        if !self.handed_out.load(Ordering::Acquire) {
            self.abandoned.store(true, Ordering::Release);
            self.fills_ended.notify_waiters();
        }
    }
}

impl Drop for FillClaim {
    fn drop(&mut self) {
        self.abandon();
    }
}

impl ControlChannel {
    /// `None` when the subscription already has `MAX_OPEN_FILLS`.
    pub(super) fn admit_fill(
        &self,
        request_id: RequestId,
        subscription_id: RequestId,
    ) -> Option<Arc<FillClaim>> {
        self.requests().admit_fill(request_id, subscription_id)
    }

    /// The fill `request`, carried by `update`, asks for; none while the
    /// subscription is paused (§3.4.1). `Err` refuses the update.
    pub(super) fn admit_update_fill(
        &self,
        defaults: &mut FillDefaults,
        update: &SubscribeUpdate,
        filter: Option<FilterType>,
        request: Option<Box<FillRequest>>,
        range_filters: &RangeFilters,
    ) -> Result<Option<PendingFill>, (RequestErrorCode, &'static str)> {
        if let Some(filter) = filter {
            defaults.filter = filter;
        }
        let Some(request) = request.filter(|_| update.forward) else {
            return Ok(None);
        };
        let ranges = request.range_filters(range_filters).range_count();
        let claim = {
            let mut requests = self.requests();
            // An update can cross PUBLISH_DONE: a subscription that has ended,
            // or ends once its fills have, takes no new fill.
            if requests
                .stream_mut(update.subscription_request_id)
                .is_none_or(|stream| stream.ending)
            {
                return Ok(None);
            }
            if ranges as u64 > self.max_filter_ranges() {
                return Err((RequestErrorCode::InvalidFilter, TOO_MANY_FILTER_RANGES));
            }
            requests
                .admit_fill(update.request_id, update.subscription_request_id)
                .ok_or((RequestErrorCode::ExcessiveLoad, "too many open fills"))?
        };
        Ok(Some(defaults.pending(
            *request,
            update.subscriber_priority,
            range_filters,
            claim,
        )))
    }

    pub(crate) fn release_fill(&self, request_id: RequestId) {
        let mut requests = self.requests();
        requests.fills.remove(&request_id);
        requests.fills_ended.notify_waiters();
    }

    /// §9.9: PUBLISH_DONE follows the end of every stream of the subscription.
    /// With fills still to end, returns at once and writes it from a task.
    pub(super) async fn publish_done(&self, done: PublishDone) -> Result<(), TransportSendError> {
        let Some(connection) = self.hold_for_fills(done.request_id)? else {
            return self.send_publish_done(done).await;
        };
        executor::spawn("PUBLISH_DONE after the fills", async move {
            wait_for_fills(&connection, done.request_id).await;
            let Some(connection) = connection.upgrade() else {
                return;
            };
            let request_id = done.request_id;
            if let Err(error) = ControlChannel::of(&connection)
                .send_publish_done(done)
                .await
            {
                tracing::debug!(request_id, %error, "could not send PUBLISH_DONE");
            }
        });
        Ok(())
    }

    /// Marks the subscription ending when PUBLISH_DONE has fills to wait for.
    fn hold_for_fills(
        &self,
        request_id: RequestId,
    ) -> Result<Option<Weak<Connection>>, TransportSendError> {
        let mut requests = self.requests();
        let Some(binding) = self.binding.get() else {
            return Ok(None);
        };
        if !requests.has_fills(request_id) {
            return Ok(None);
        }
        let Some(stream) = requests.stream_mut(request_id) else {
            return Ok(None);
        };
        if mem::replace(&mut stream.ending, true) {
            return Err(TransportSendError::ClosedStream);
        }
        // The track is free for a new subscription while the fills end.
        requests.subscriptions.ended(request_id);
        Ok(Some(binding.connection.clone()))
    }

    /// Resets and frees the fills of `before` that have written nothing since
    /// it was taken. One the application holds and has not opened gets its
    /// stream here, as a failed fill has one (§3.4.1).
    async fn reset_stalled_fills(&self, before: &HashMap<RequestId, u64>) {
        let mut stalled = Vec::new();
        let mut unopened = Vec::new();
        {
            let mut requests = self.requests();
            requests.fills.retain(|request_id, fill| {
                let stalls = before.get(request_id) == Some(&fill.written());
                if stalls {
                    tracing::debug!(request_id, "a fill made no progress; ending it");
                    match mem::take(&mut fill.response) {
                        Some(response) => stalled.push(response),
                        None if fill.handed_out.load(Ordering::Acquire) => {
                            unopened.push((*request_id, fill.subscription_id));
                        }
                        None => {}
                    }
                }
                !stalls
            });
            requests.fills_ended.notify_waiters();
        }
        Self::reset_fills(stalled).await;
        for (request_id, subscription_id) in unopened {
            if let Err(error) = self.open_reset_fill(request_id, subscription_id).await {
                tracing::debug!(request_id, %error, "could not open a fill fetch stream to reset it");
            }
        }
    }

    /// Opens the fill fetch stream of `request_id`, counts it for PUBLISH_DONE
    /// and resets it after its FETCH_HEADER.
    async fn open_reset_fill(
        &self,
        request_id: RequestId,
        subscription_id: RequestId,
    ) -> anyhow::Result<()> {
        let connection = self
            .binding
            .get()
            .and_then(|binding| binding.connection.upgrade())
            .ok_or_else(|| anyhow::anyhow!("the connection is gone"))?;
        // Waits for stream credit no longer than for a fill's progress.
        let stream = executor::timeout(
            FILL_STALL_GRACE,
            connection.open_uni(FETCH_TRANSPORT_PRIORITY),
        )
        .await
        .map_err(|()| anyhow::anyhow!("no stream credit"))??;
        if let Some(stream) = self.requests().stream_mut(subscription_id) {
            stream.fill_streams += 1;
        }
        let response = StreamSender::new(stream);
        response
            .send(
                &connection
                    .control
                    .version()
                    .encode_fetch_header(request_id)?,
            )
            .await?;
        response.reset(cancelled()).await?;
        Ok(())
    }

    /// Takes the PUBLISH_DONE of `request_id` for its failed REQUEST_UPDATE.
    /// False once another caller has taken the stream to write it.
    pub(super) fn claim_publish_done(&self, request_id: RequestId) -> bool {
        self.requests()
            .stream_mut(request_id)
            .map(|stream| stream.update_failed = true)
            .is_some()
    }

    /// Resets every fill of a subscription that ends without waiting for them.
    pub(super) async fn abort_fills(&self, subscription_id: RequestId) {
        let fills = Self::take_fills(&mut self.requests(), subscription_id);
        Self::reset_fills(fills).await;
    }

    /// The stream of an admitted fill, counted for PUBLISH_DONE (§9.9).
    pub(super) fn attach_fill_response(
        requests: &mut Requests,
        request_id: RequestId,
        response: &Arc<StreamSender>,
    ) -> bool {
        let Some(fill) = requests.fills.get_mut(&request_id) else {
            return false;
        };
        if fill.response.is_some() {
            return false;
        }
        fill.response = Some(response.clone());
        let subscription_id = fill.subscription_id;
        if let Some(stream) = requests.stream_mut(subscription_id) {
            stream.fill_streams += 1;
        }
        true
    }

    pub(super) fn take_fills(
        requests: &mut Requests,
        subscription_id: RequestId,
    ) -> Vec<Arc<StreamSender>> {
        let mut responses = Vec::new();
        requests.fills.retain(|_, fill| {
            let ends = fill.subscription_id == subscription_id;
            if ends {
                responses.extend(mem::take(&mut fill.response));
            }
            !ends
        });
        requests.fills_ended.notify_waiters();
        responses
    }

    /// §3.4.1: a cancelled subscription resets its open fills. Spawned, as a
    /// fill blocked on flow control holds its stream until it is read.
    pub(super) fn cancel_fills(responses: Vec<Arc<StreamSender>>) {
        if responses.is_empty() {
            return;
        }
        executor::spawn(
            "reset the fills of an ended subscription",
            Self::reset_fills(responses),
        );
    }

    pub(super) async fn reset_fills(responses: Vec<Arc<StreamSender>>) {
        for response in responses {
            if let Err(error) = response.reset(cancelled()).await {
                tracing::debug!(%error, "could not reset a fill fetch stream");
            }
        }
    }
}

impl ServedFill {
    /// No stream is open and none will be.
    fn is_abandoned(&self) -> bool {
        self.response.is_none() && self.abandoned.load(Ordering::Acquire)
    }

    fn written(&self) -> u64 {
        self.response
            .as_ref()
            .map_or(0, |response| response.written())
    }
}

impl Requests {
    /// The request a subscription lives on: a SUBSCRIBE or a PUBLISH.
    pub(super) fn stream_mut(&mut self, request_id: RequestId) -> Option<&mut RequestStream> {
        match self.incoming.get_mut(&request_id) {
            Some(stream) => Some(stream),
            None => self.outgoing.get_mut(&request_id),
        }
    }

    fn admit_fill(
        &mut self,
        request_id: RequestId,
        subscription_id: RequestId,
    ) -> Option<Arc<FillClaim>> {
        self.fills.retain(|_, fill| !fill.is_abandoned());
        let open = self
            .fills
            .values()
            .filter(|fill| fill.subscription_id == subscription_id)
            .count();
        if open >= MAX_OPEN_FILLS {
            return None;
        }
        let abandoned = Arc::new(AtomicBool::new(false));
        let handed_out = Arc::new(AtomicBool::new(false));
        self.fills.insert(
            request_id,
            ServedFill {
                subscription_id,
                response: None,
                abandoned: abandoned.clone(),
                handed_out: handed_out.clone(),
            },
        );
        Some(Arc::new(FillClaim {
            abandoned,
            handed_out,
            fills_ended: self.fills_ended.clone(),
        }))
    }

    fn has_fills(&self, subscription_id: RequestId) -> bool {
        self.fills
            .values()
            .any(|fill| fill.subscription_id == subscription_id && !fill.is_abandoned())
    }
}

/// Returns once the subscription has no fill left, resetting those that stall.
async fn wait_for_fills(connection: &Weak<Connection>, subscription_id: RequestId) {
    loop {
        let Some(upgraded) = connection.upgrade() else {
            return;
        };
        let (before, ended) = {
            let requests = ControlChannel::of(&upgraded).requests();
            let before = requests
                .fills
                .iter()
                .filter(|(_, fill)| fill.subscription_id == subscription_id)
                .map(|(request_id, fill)| (*request_id, fill.written()))
                .collect::<HashMap<_, _>>();
            (before, requests.fills_ended.clone())
        };
        drop(upgraded);
        let gone = async {
            loop {
                let notified = ended.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let left = connection.upgrade().is_some_and(|connection| {
                    ControlChannel::of(&connection)
                        .requests()
                        .has_fills(subscription_id)
                });
                if !left {
                    return;
                }
                notified.await;
            }
        };
        if executor::timeout(FILL_STALL_GRACE, gone).await.is_ok() {
            return;
        }
        if let Some(connection) = connection.upgrade() {
            ControlChannel::of(&connection)
                .reset_stalled_fills(&before)
                .await;
        }
    }
}

#[cfg(test)]
mod tests;
