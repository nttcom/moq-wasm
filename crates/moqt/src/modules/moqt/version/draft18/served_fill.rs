//! The fill fetch streams a publisher serves (draft-23 §3.4): what a
//! FILL_PARAMETERS asks for, and the fills open on each subscription.

use std::{mem, sync::Arc, time::Duration};

use super::{
    ControlChannel, Requests, cancelled, messages,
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
        error_codes::RequestErrorCode,
    },
    data_plane::stream::stream_sender::StreamSender,
    domains::{connection::LogicalId, fetch_range, session_context::SessionContext},
};

/// How many fills of one subscription may be open at once; an update asking
/// for one more is refused with EXCESSIVE_LOAD (§9.19.15).
pub(super) const MAX_OPEN_FILLS: usize = 4;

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
}

impl PendingFill {
    /// Frees the fill's place when its range is empty, which opens no stream.
    pub(crate) fn resolve(
        &self,
        session: &SessionContext,
        request_id: u64,
        largest: Option<Location>,
    ) -> Option<Fill> {
        let Some((start_location, end_location)) =
            largest.and_then(|largest| fill_range(self.filter, largest))
        else {
            if let Some((connection, wire_id)) = session.connection_of(LogicalId::new(request_id)) {
                connection.control.release_fill(wire_id);
            }
            return None;
        };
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
}

impl ControlChannel {
    /// `false` when the subscription already has `MAX_OPEN_FILLS`.
    pub(super) fn admit_fill(&self, request_id: RequestId, subscription_id: RequestId) -> bool {
        let mut requests = self.requests();
        let open = requests
            .fills
            .values()
            .filter(|fill| fill.subscription_id == subscription_id)
            .count();
        if open >= MAX_OPEN_FILLS {
            return false;
        }
        requests.fills.insert(
            request_id,
            ServedFill {
                subscription_id,
                response: None,
            },
        );
        true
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
        if ranges as u64 > self.max_filter_ranges() {
            return Err((RequestErrorCode::InvalidFilter, TOO_MANY_FILTER_RANGES));
        }
        if !self.admit_fill(update.request_id, update.subscription_request_id) {
            return Err((RequestErrorCode::ExcessiveLoad, "too many open fills"));
        }
        Ok(Some(defaults.pending(
            *request,
            update.subscriber_priority,
            range_filters,
        )))
    }

    pub(crate) fn release_fill(&self, request_id: RequestId) {
        self.requests().fills.remove(&request_id);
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
        let subscription = match requests.incoming.get_mut(&subscription_id) {
            Some(stream) => Some(stream),
            None => requests.outgoing.get_mut(&subscription_id),
        };
        if let Some(stream) = subscription {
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

#[cfg(test)]
mod tests;
