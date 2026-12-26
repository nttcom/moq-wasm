use std::sync::Arc;

use crate::{
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::{filter_type::FilterType, range_filter::RangeFilterUpdate},
                subscribe_update::SubscribeUpdate,
            },
            handler::update_answer::{self, SlotOutcome, UpdateAnswerSlot},
        },
        domains::{connection::Connection, session_context::SessionContext},
        version::{
            Version,
            draft18::served_fill::{Fill, PendingFill},
        },
    },
    object::Location,
};

pub(crate) type UpdateAnswerReceiver = update_answer::UpdateAnswerReceiver<Option<Location>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateAnswer {
    /// The update is accepted. `largest_told` is whether the peer was given
    /// the Largest Object: only one so given by an update that turns Forward
    /// on becomes the subscription's Joining Location (draft-18 §5.1).
    Accepted { largest_told: bool },
    /// The update was answered REQUEST_ERROR because the application did not
    /// answer in time. draft-18 §10.9.1: the publisher MUST then end the
    /// subscription with PUBLISH_DONE UPDATE_FAILED; the update is not
    /// applied.
    Failed,
}

#[derive(Clone, Debug)]
pub struct SubscribeUpdateHandler {
    pub(crate) session_context: Arc<SessionContext>,
    answer_slot: UpdateAnswerSlot<Option<Location>>,
    version: Version,
    request_id: u64,
    subscription_request_id: u64,
    filter: Option<FilterType>,
    subscriber_priority: u8,
    forward: bool,
    delivery_timeout: Option<u64>,
    new_group_request: Option<u64>,
    range_filters: RangeFilterUpdate,
    /// Boxed to keep `SessionEvent` small.
    fill: Option<Box<PendingFill>>,
}

impl SubscribeUpdateHandler {
    pub(crate) fn answered(
        session_context: Arc<SessionContext>,
        connection: &Connection,
        subscribe_update: SubscribeUpdate,
        filter: Option<FilterType>,
    ) -> (Self, UpdateAnswerReceiver) {
        let (answer_slot, answer_receiver) = UpdateAnswerSlot::new();
        let handler = Self {
            session_context,
            answer_slot,
            version: connection.control.version(),
            request_id: connection
                .register_request(subscribe_update.request_id)
                .get(),
            subscription_request_id: subscribe_update.subscription_request_id,
            filter,
            subscriber_priority: subscribe_update.subscriber_priority,
            forward: subscribe_update.forward,
            delivery_timeout: subscribe_update.delivery_timeout,
            new_group_request: subscribe_update.new_group_request,
            range_filters: subscribe_update.range_filters,
            fill: None,
        };
        (handler, answer_receiver)
    }

    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    pub(crate) fn with_fill(self, fill: Option<PendingFill>) -> Self {
        Self {
            fill: fill.map(Box::new),
            ..self
        }
    }

    /// The fill the update's FILL_PARAMETERS ask for, as
    /// `SubscribeHandler::fill`. Its Request ID is the update's.
    pub fn fill(&self, largest: Option<Location>) -> Option<Fill> {
        self.fill.as_ref()?.resolve(self.request_id, largest)
    }

    #[cfg(test)]
    pub(crate) fn answer_slot(&self) -> &UpdateAnswerSlot<Option<Location>> {
        &self.answer_slot
    }

    pub(crate) fn with_subscription_request_id(self, subscription_request_id: u64) -> Self {
        Self {
            subscription_request_id,
            ..self
        }
    }

    pub(crate) fn version(&self) -> Version {
        self.version
    }

    pub fn subscription_request_id(&self) -> u64 {
        self.subscription_request_id
    }

    /// The subscription filter the update asks for; `None` keeps the current
    /// one (draft-18 §10.2.9).
    /// A relative filter is resolved
    /// against the publisher's Largest Object, as for a new subscription.
    pub fn filter(&self) -> Option<FilterType> {
        self.filter
    }

    pub fn subscriber_priority(&self) -> u8 {
        self.subscriber_priority
    }

    pub fn forward(&self) -> bool {
        self.forward
    }

    pub fn delivery_timeout(&self) -> Option<u64> {
        self.delivery_timeout
    }

    /// The update's NEW_GROUP_REQUEST (draft-18 §10.2.13): the largest Group
    /// ID the subscriber knows plus 1, 0 when it knows none. `None` when the
    /// update does not ask for a new group.
    pub fn new_group_request(&self) -> Option<u64> {
        self.new_group_request
    }

    /// What the update changes of the subscription's Range Filters (draft-23
    /// §9.5); `RangeFilters::apply` gives the filters then in force, which
    /// are within this side's `max_filter_ranges`.
    pub fn range_filter_update(&self) -> &RangeFilterUpdate {
        &self.range_filters
    }

    /// Accepts the update. draft-18 answers it with REQUEST_OK carrying
    /// `largest` as LARGEST_OBJECT (§10.2.11: required once the track has
    /// objects); dropping every clone unanswered sends it without. An update
    /// left unanswered for the control message timeout is answered
    /// REQUEST_ERROR TIMEOUT instead, and this returns
    /// `UpdateAnswer::Failed`. Answers go out in the order the updates
    /// arrived, so a later one waits for this one.
    pub fn ok(&self, largest: Option<Location>) -> UpdateAnswer {
        match self.answer_slot.answer(largest) {
            SlotOutcome::Delivered => UpdateAnswer::Accepted { largest_told: true },
            SlotOutcome::AlreadyAnswered | SlotOutcome::Undelivered => UpdateAnswer::Accepted {
                largest_told: false,
            },
            SlotOutcome::TimedOut => UpdateAnswer::Failed,
        }
    }
}
