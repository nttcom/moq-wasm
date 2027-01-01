use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use crate::{
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::filter_type::FilterType, subscribe_update::SubscribeUpdate,
            },
            handler::update_answer::{self, SlotOutcome, UpdateAnswerSlot},
        },
        domains::{
            connection::{Connection, LogicalRequestId, RequestRef, WireRequestId},
            session_context::SessionContext,
        },
        version::Version,
    },
    object::Location,
};

pub(crate) type UpdateAnswerReceiver = update_answer::UpdateAnswerReceiver<Option<Location>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateAnswer {
    /// The update is accepted. `largest_told` is whether the peer was given
    /// the Largest Object: only one so given by an update that turns Forward
    /// on becomes the subscription's Joining Location (draft-18 §5.1);
    /// draft-14 joins at the SUBSCRIBE_OK's Largest Location (§9.16.2).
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
    /// The connection the update arrived on.
    pub(crate) connection: Weak<Connection>,
    answer_slot: Option<UpdateAnswerSlot<Option<Location>>>,
    version: Version,
    request_id: LogicalRequestId,
    subscription: RequestRef,
    filter: Option<FilterType>,
    subscriber_priority: u8,
    forward: bool,
    delivery_timeout: Option<Duration>,
    new_group_request: Option<u64>,
}

impl SubscribeUpdateHandler {
    pub(crate) fn new(
        session_context: Arc<SessionContext>,
        connection: &Arc<Connection>,
        subscribe_update: SubscribeUpdate,
    ) -> Self {
        let filter = FilterType::absolute(
            subscribe_update.start_location,
            subscribe_update.end_group_plus_one,
        );
        Self::with_filter(session_context, connection, subscribe_update, Some(filter))
    }

    pub(crate) fn answered(
        session_context: Arc<SessionContext>,
        connection: &Arc<Connection>,
        subscribe_update: SubscribeUpdate,
        filter: Option<FilterType>,
    ) -> (Self, UpdateAnswerReceiver) {
        let (slot, answer_receiver) = UpdateAnswerSlot::new();
        let handler = Self {
            answer_slot: Some(slot),
            ..Self::with_filter(session_context, connection, subscribe_update, filter)
        };
        (handler, answer_receiver)
    }

    fn with_filter(
        session_context: Arc<SessionContext>,
        connection: &Arc<Connection>,
        subscribe_update: SubscribeUpdate,
        filter: Option<FilterType>,
    ) -> Self {
        Self {
            session_context,
            connection: Arc::downgrade(connection),
            answer_slot: None,
            version: connection.control.version(),
            request_id: connection
                .register_request(WireRequestId::new(subscribe_update.request_id)),
            subscription: RequestRef::Wire(WireRequestId::new(
                subscribe_update.subscription_request_id,
            )),
            filter,
            subscriber_priority: subscribe_update.subscriber_priority,
            forward: subscribe_update.forward,
            delivery_timeout: subscribe_update.delivery_timeout.map(Duration::from_millis),
            new_group_request: subscribe_update.new_group_request,
        }
    }

    pub fn request_id(&self) -> u64 {
        self.request_id.get()
    }

    #[cfg(test)]
    pub(crate) fn answer_slot(&self) -> Option<&UpdateAnswerSlot<Option<Location>>> {
        self.answer_slot.as_ref()
    }

    pub(crate) fn with_subscription_request_id(self, request_id: LogicalRequestId) -> Self {
        Self {
            subscription: RequestRef::Logical(request_id),
            ..self
        }
    }

    pub(crate) fn subscription(&self) -> RequestRef {
        self.subscription
    }

    pub fn subscription_request_id(&self) -> u64 {
        self.subscription.logical_without_router().get()
    }

    /// The subscription filter the update asks for; `None` keeps the current
    /// one (draft-18 §10.2.9).
    /// A draft-14 SUBSCRIBE_UPDATE always states its range (§9.10), as an
    /// AbsoluteStart or AbsoluteRange filter. A relative filter is resolved
    /// against the publisher's Largest Object, as for a new subscription.
    pub fn filter(&self) -> Option<FilterType> {
        self.filter
    }

    pub(crate) fn version(&self) -> Version {
        self.version
    }

    pub fn subscriber_priority(&self) -> u8 {
        self.subscriber_priority
    }

    pub fn forward(&self) -> bool {
        self.forward
    }

    pub fn delivery_timeout(&self) -> Option<Duration> {
        self.delivery_timeout
    }

    /// The update's NEW_GROUP_REQUEST (draft-18 §10.2.13): the largest Group
    /// ID the subscriber knows plus 1, 0 when it knows none. `None` when the
    /// update does not ask for a new group; always `None` for draft-14.
    pub fn new_group_request(&self) -> Option<u64> {
        self.new_group_request
    }

    /// Whether the session's draft lets the update move the Start Location
    /// back or the End Group out: draft-14 refuses, and the publisher closes
    /// the session with PROTOCOL_VIOLATION (§9.10); draft-18 allows it
    /// (§10.9.1).
    pub fn may_widen(&self) -> bool {
        match self.version {
            Version::Draft14 => false,
            Version::Draft18 => true,
        }
    }

    /// Accepts the update. draft-18 answers it with REQUEST_OK carrying
    /// `largest` as LARGEST_OBJECT (§10.2.11: required once the track has
    /// objects); dropping every clone unanswered sends it without. An update
    /// left unanswered for the control message timeout is answered
    /// REQUEST_ERROR TIMEOUT instead, and this returns
    /// `UpdateAnswer::Failed`. Answers go out in the order the updates
    /// arrived, so a later one waits for this one. No-op for draft-14, whose
    /// SUBSCRIBE_UPDATE has no answer.
    pub fn ok(&self, largest: Option<Location>) -> UpdateAnswer {
        let Some(slot) = &self.answer_slot else {
            return UpdateAnswer::Accepted {
                largest_told: false,
            };
        };
        match slot.answer(largest) {
            SlotOutcome::Delivered => UpdateAnswer::Accepted { largest_told: true },
            SlotOutcome::AlreadyAnswered | SlotOutcome::Undelivered => UpdateAnswer::Accepted {
                largest_told: false,
            },
            SlotOutcome::TimedOut => UpdateAnswer::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::test_support::{
        published_track, published_track_between, received_subscribe_update,
        spawn_connected_draft18_sessions,
    };

    #[tokio::test]
    async fn a_draft14_update_may_not_widen_its_subscription() {
        // Arrange
        let track = published_track("update-handler-widen-14").await;
        let update = received_subscribe_update(&track).await;

        // Act / Assert: draft-14 §9.10
        assert!(!update.may_widen());
    }

    #[tokio::test]
    async fn a_draft18_update_may_widen_its_subscription() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("update-handler-widen-18", "moqt").await;
        let track = published_track_between(client, server).await;
        let update = received_subscribe_update(&track).await;

        // Act / Assert: draft-18 §10.9.1
        assert!(update.may_widen());
    }
}
