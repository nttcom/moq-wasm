use std::future::Future;

use futures::{StreamExt, stream::FuturesOrdered};
use tokio::sync::{oneshot, watch};

use super::{super::Revision, emit};
use crate::modules::moqt::names::TrackNamespace;
use crate::{
    SessionEvent,
    modules::{
        executor::BoxFuture,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::{
                        filter_type::FilterType,
                        location::Location,
                        range_filter::{RangeFilterUpdate, RangeFilters},
                    },
                    subscribe_update::SubscribeUpdate,
                },
                enums::RequestId,
                error_codes::RequestErrorCode,
                handler::{
                    subscribe_namespace_update_handler::{
                        NamespaceUpdateAnswerReceiver, PrefixUpdateDecision,
                    },
                    subscribe_update_handler::{SubscribeUpdateHandler, UpdateAnswerReceiver},
                    update_answer::DueAnswer,
                },
            },
            data_plane::stream::stream_sender::StreamSender,
            version::{
                self,
                draft18::{Scope, messages, parameters::Parameter, served_fill::PendingFill},
            },
        },
    },
};

pub(super) fn emit_update(
    scope: &Scope,
    update: SubscribeUpdate,
    filter: Option<FilterType>,
    fill: Option<PendingFill>,
) -> UpdateAnswerReceiver {
    let (handler, answer_receiver) =
        SubscribeUpdateHandler::answered(scope.session.clone(), &scope.connection, update, filter);
    emit(
        scope,
        SessionEvent::SubscribeUpdate(handler.with_fill(fill)),
    );
    answer_receiver
}

pub(super) struct UpdateAnswers<T>(FuturesOrdered<BoxFuture<T>>);

impl<T> Default for UpdateAnswers<T> {
    fn default() -> Self {
        Self(FuturesOrdered::new())
    }
}

impl<T> UpdateAnswers<T> {
    pub(super) fn push(&mut self, answer: BoxFuture<T>) {
        self.0.push_back(answer);
    }

    pub(super) async fn next(&mut self) -> T {
        match self.0.next().await {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpdateReply {
    Answered(Option<Location>),
    TimedOut,
}

pub(super) enum DueUpdate {
    Subscription(UpdateReply),
    NamespacePrefix {
        prefix: TrackNamespace,
        decision: PrefixUpdateDecision,
        moved_sender: Option<oneshot::Sender<()>>,
    },
    /// An update this side refuses, which ends the request once every update
    /// before it is answered (draft-23 §9.5).
    Refusal(RequestErrorCode, &'static str),
    Silent,
}

pub(super) fn due_refusal(code: RequestErrorCode, reason: &'static str) -> BoxFuture<DueUpdate> {
    Box::pin(std::future::ready(DueUpdate::Refusal(code, reason)))
}

/// Request-stream answers go out in request order: an update's answer and
/// its timeout start only once the request's own answer is written. A closed
/// gate means the request was refused or cancelled, so the reply is silent.
pub(super) async fn after_answer(
    mut gate: watch::Receiver<bool>,
    answer: impl Future<Output = DueUpdate>,
) -> DueUpdate {
    if gate.wait_for(|written| *written).await.is_err() {
        return DueUpdate::Silent;
    }
    answer.await
}

pub(super) async fn subscription_answer(answer_receiver: UpdateAnswerReceiver) -> UpdateReply {
    match answer_receiver
        .within(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT)
        .await
    {
        DueAnswer::Answered(largest) => UpdateReply::Answered(largest),
        DueAnswer::Dropped => UpdateReply::Answered(None),
        DueAnswer::TimedOut => UpdateReply::TimedOut,
    }
}

pub(super) async fn namespace_prefix_answer(
    answer_receiver: NamespaceUpdateAnswerReceiver,
    prefix: TrackNamespace,
) -> DueUpdate {
    let (decision, moved_sender) = match answer_receiver
        .within(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT)
        .await
    {
        DueAnswer::Answered((decision, moved_sender)) => (decision, Some(moved_sender)),
        DueAnswer::Dropped => (
            Err((
                RequestErrorCode::NotSupported,
                "namespace prefix update not handled".to_string(),
            )),
            None,
        ),
        DueAnswer::TimedOut => {
            tracing::warn!("namespace prefix update not answered in time; answering REQUEST_ERROR");
            (
                Err((
                    RequestErrorCode::Timeout,
                    "update not answered in time".to_string(),
                )),
                None,
            )
        }
    };
    DueUpdate::NamespacePrefix {
        prefix,
        decision,
        moved_sender,
    }
}

pub(super) async fn send_update_answer(
    revision: Revision,
    sender: &StreamSender,
    answer: UpdateReply,
) {
    let message = match answer {
        UpdateReply::Answered(largest) => messages::encode_request_update_ok(revision, largest),
        UpdateReply::TimedOut => {
            tracing::warn!("REQUEST_UPDATE not answered in time; answering REQUEST_ERROR");
            messages::encode_request_error(
                revision,
                RequestErrorCode::Timeout,
                "update not answered in time",
            )
        }
    };
    if let Ok(message) = message
        && let Err(error) = sender.send(&message).await
    {
        tracing::debug!(%error, "could not answer REQUEST_UPDATE");
    }
}

pub(super) fn update_baseline(
    subscription_request_id: RequestId,
    subscriber_priority: u8,
    forward: bool,
    filter: FilterType,
    delivery_timeout: Option<u64>,
) -> SubscribeUpdate {
    let (start_location, end_group) = filter_range(filter);
    SubscribeUpdate {
        request_id: subscription_request_id,
        subscription_request_id,
        start_location,
        end_group,
        subscriber_priority,
        forward,
        authorization_tokens: vec![],
        delivery_timeout,
        new_group_request: None,
        range_filters: RangeFilterUpdate::default(),
    }
}

fn filter_range(filter: FilterType) -> (Location, u64) {
    let start = filter
        .start_location(None)
        .expect("a filter without a Largest Object has a Start Location");
    (start, filter.update_end_group())
}

/// Applies `update` to the filters in force, unless it takes them past the
/// `limit` of ranges (draft-23 §9.1.6), which leaves them as they are.
pub(super) fn apply_range_filters(
    in_force: &mut RangeFilters,
    update: &RangeFilterUpdate,
    limit: u64,
) -> bool {
    let mut updated = in_force.clone();
    updated.apply(update.clone());
    let fits = updated.range_count() as u64 <= limit;
    if fits {
        *in_force = updated;
    }
    fits
}

pub(super) fn apply_update(
    baseline: &mut SubscribeUpdate,
    request_id: RequestId,
    parameters: Vec<Parameter>,
) -> (SubscribeUpdate, Option<FilterType>) {
    baseline.request_id = request_id;
    baseline.authorization_tokens.clear();
    baseline.new_group_request = None;
    let mut updated_filter = None;
    for parameter in parameters {
        match parameter {
            Parameter::SubscriberPriority(priority) => baseline.subscriber_priority = priority,
            Parameter::Forward(forward) => baseline.forward = forward,
            Parameter::AuthorizationToken(token) => baseline.authorization_tokens.push(token),
            Parameter::ObjectDeliveryTimeout(timeout) => baseline.delivery_timeout = Some(timeout),
            Parameter::SubscriptionFilter(filter) => {
                (baseline.start_location, baseline.end_group) = filter_range(filter);
                updated_filter = Some(filter);
            }
            Parameter::NewGroupRequest(group) => baseline.new_group_request = Some(group),
            _ => {}
        }
    }
    (baseline.clone(), updated_filter)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::single_range_in_vec_init,
        reason = "a filter may hold one range"
    )]

    use bytes::Bytes;

    use super::{Parameter, apply_range_filters, apply_update, update_baseline};
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::range_filter::{
        FilterTarget, RangeFilter, RangeFilterChange, RangeFilterUpdate, RangeFilters,
    };
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
        authorization_token::AuthorizationToken, filter_type::FilterType, location::Location,
    };

    #[test]
    fn an_update_past_the_range_limit_leaves_the_filters_in_force() {
        // Arrange: one range of the two allowed
        let filter = |target, ranges| RangeFilter::new(0, target, ranges).unwrap();
        let start = RangeFilters::new(vec![filter(FilterTarget::ObjectId, vec![0..=0])]).unwrap();
        let mut in_force = start.clone();
        let two_more = RangeFilterUpdate::new(vec![RangeFilterChange::Set(filter(
            FilterTarget::SubgroupId,
            vec![0..=0, 2..=2],
        ))])
        .unwrap();

        // Act
        let applied = apply_range_filters(&mut in_force, &two_more, 2);

        // Assert
        assert!(!applied);
        assert_eq!(in_force, start);
    }

    #[test]
    fn an_update_applies_only_the_parameters_it_carries() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, Some(500));
        let token = AuthorizationToken::UseValue {
            token_type: 1,
            token_value: Bytes::from_static(b"token"),
        };
        let filter = FilterType::AbsoluteStart {
            location: Location {
                group_id: 4,
                object_id: 1,
            },
        };
        let parameters = vec![
            Parameter::AuthorizationToken(token.clone()),
            Parameter::ObjectDeliveryTimeout(900),
            Parameter::SubscriptionFilter(filter),
        ];

        // Act
        let (update, updated_filter) = apply_update(&mut baseline, 6, parameters);

        // Assert: the priority and forward state are kept from the baseline
        assert_eq!(update.request_id, 6);
        assert_eq!(update.subscription_request_id, 2);
        assert_eq!(update.subscriber_priority, 10);
        assert!(update.forward);
        assert_eq!(update.authorization_tokens, vec![token]);
        assert_eq!(update.delivery_timeout, Some(900));
        assert_eq!(
            update.start_location,
            Location {
                group_id: 4,
                object_id: 1
            }
        );
        assert_eq!(update.end_group, 0);
        assert_eq!(updated_filter, Some(filter));
    }

    #[test]
    fn an_absolute_range_update_ends_one_group_past_its_last() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, None);
        let parameters = vec![Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
            location: Location {
                group_id: 4,
                object_id: 1,
            },
            end_group: 7,
        })];

        // Act
        let (update, _) = apply_update(&mut baseline, 6, parameters);

        // Assert: as in draft-14's SUBSCRIBE_UPDATE
        assert_eq!(
            update.start_location,
            Location {
                group_id: 4,
                object_id: 1
            }
        );
        assert_eq!(update.end_group, 8);
    }

    #[test]
    fn a_range_to_the_largest_group_id_applies_as_an_open_end() {
        // Arrange
        let mut baseline = update_baseline(2, 10, true, FilterType::LargestObject, None);
        let start = Location {
            group_id: 4,
            object_id: 1,
        };
        let parameters = vec![Parameter::SubscriptionFilter(FilterType::AbsoluteRange {
            location: start,
            end_group: u64::MAX,
        })];

        // Act
        let (update, _) = apply_update(&mut baseline, 6, parameters);

        // Assert: the last group plus 1 does not fit in a u64, and an open end holds the same groups
        assert_eq!(update.start_location, start);
        assert_eq!(update.end_group, 0);
    }

    mod properties {
        use crate::modules::moqt::version::draft18::Revision;
        use bytes::BytesMut;
        use proptest::{collection::vec, prelude::*};

        use super::super::{apply_update, update_baseline};
        use crate::modules::moqt::control_plane::control_messages::messages::{
            parameters::filter_type::FilterType, subscribe_update::SubscribeUpdate,
        };
        use crate::modules::moqt::version::draft18::{
            messages::{Message, decode_message, encode_request_update, take_message},
            parameters::Parameter,
        };
        use crate::modules::test_support::control_message_strategies::{
            draft18_filter_type, draft18_subscribe_update,
        };
        use crate::modules::test_support::object_strategies::vi64;

        fn decode_parameters(mut framed: BytesMut) -> (u64, Vec<Parameter>) {
            let (message_type, payload) = take_message(Revision::Draft18, &mut framed).unwrap();
            match decode_message(Revision::Draft18, message_type, payload) {
                Ok(Message::RequestUpdate(update)) => (update.request_id, update.parameters),
                decoded => panic!("decoded {decoded:?}"),
            }
        }

        fn unsendable(update: &SubscribeUpdate) -> bool {
            update.end_group != 0 && update.end_group - 1 < update.start_location.group_id
        }

        fn filter_holds(filter: &FilterType, group: u64) -> bool {
            match filter {
                FilterType::AbsoluteStart { location } => group >= location.group_id,
                FilterType::AbsoluteRange {
                    location,
                    end_group,
                } => (location.group_id..=*end_group).contains(&group),
                FilterType::LargestObject | FilterType::NextGroupStart => true,
            }
        }

        fn update_holds(update: &SubscribeUpdate, group: u64) -> bool {
            group >= update.start_location.group_id
                && (update.end_group == 0 || group < update.end_group)
        }

        proptest! {
            #[test]
            fn request_updates_carry_the_model_updates_but_cannot_unset_a_delivery_timeout(
                delivery_timeout in proptest::option::of(vi64()),
                updates in vec(draft18_subscribe_update(), 1..8),
            ) {
                // Arrange
                let mut baseline =
                    update_baseline(2, 128, true, FilterType::LargestObject, delivery_timeout);
                let mut expected = baseline.clone();

                for update in updates {
                    // Act
                    let encoded = encode_request_update(Revision::Draft18, update.request_id, &update);

                    // Assert: a parameter a REQUEST_UPDATE omits keeps its value (§10.9), and NEW_GROUP_REQUEST goes in its own update
                    prop_assert_eq!(encoded.is_err(), unsendable(&update));
                    let Ok(framed) = encoded else { continue };
                    let (request_id, parameters) = decode_parameters(framed);
                    let (applied, _) = apply_update(&mut baseline, request_id, parameters);
                    expected = SubscribeUpdate {
                        subscription_request_id: expected.subscription_request_id,
                        delivery_timeout: update.delivery_timeout.or(expected.delivery_timeout),
                        new_group_request: None,
                        ..update
                    };
                    prop_assert_eq!(&applied, &expected);
                    prop_assert_eq!(&baseline, &expected);
                }
            }

            #[test]
            fn a_received_filter_holds_the_same_groups_once_applied(
                filter in draft18_filter_type(),
                group in vi64(),
            ) {
                // Arrange: a received range never ends before its start, as End Group Delta is unsigned
                prop_assume!(!matches!(
                    filter,
                    FilterType::AbsoluteRange { location, end_group } if end_group < location.group_id
                ));
                let mut baseline = update_baseline(2, 128, true, FilterType::LargestObject, None);
                let start = match filter {
                    FilterType::AbsoluteStart { location } | FilterType::AbsoluteRange { location, .. } => location.group_id,
                    FilterType::LargestObject | FilterType::NextGroupStart => 0,
                };
                let end = match filter {
                    FilterType::AbsoluteRange { end_group, .. } => end_group,
                    _ => u64::MAX,
                };

                // Act
                let (applied, carried) =
                    apply_update(&mut baseline, 4, vec![Parameter::SubscriptionFilter(filter)]);

                // Assert: a relative filter's groups are decided by the publisher, so its range is every group
                prop_assert_eq!(carried, Some(filter));
                for group in [group, start.wrapping_sub(1), start, end, end.wrapping_add(1)] {
                    prop_assert_eq!(update_holds(&applied, group), filter_holds(&filter, group), "group {}", group);
                }
            }
        }
    }
}
