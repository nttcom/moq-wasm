//! REQUEST_UPDATEs read on a request stream, applied in draft-14's
//! SUBSCRIBE_UPDATE form, and the answers due for them (§10.9).

use futures::{StreamExt, stream::FuturesOrdered};
use tokio::sync::oneshot;

use super::emit;
use crate::{
    SessionEvent,
    modules::{
        executor::BoxFuture,
        moqt::{
            control_plane::{
                control_messages::messages::{
                    parameters::{filter_type::FilterType, location::Location},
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
                draft18::{Scope, messages, parameters::Parameter},
            },
        },
    },
};

pub(super) fn emit_update(
    scope: &Scope,
    update: SubscribeUpdate,
    filter: Option<FilterType>,
) -> UpdateAnswerReceiver {
    let (handler, answer_receiver) =
        SubscribeUpdateHandler::answered(scope.session.clone(), &scope.connection, update, filter);
    emit(scope, SessionEvent::SubscribeUpdate(handler));
    answer_receiver
}

/// The pending answers to one request stream's REQUEST_UPDATEs, yielded in
/// arrival order (§10.9: exactly one REQUEST_OK or REQUEST_ERROR each). Each
/// waits for its handler at most the control message timeout, counted from
/// its arrival.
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

    /// The next answer to write; pending while no update awaits one.
    pub(super) async fn next(&mut self) -> T {
        match self.0.next().await {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

/// An answer due on a peer's request stream.
pub(super) enum DueUpdate {
    /// See `subscription_answer`.
    Subscription(Option<Option<Location>>),
    /// Move the namespace subscription to `prefix` and signal `moved_sender`,
    /// or refuse the update and end the subscription.
    NamespacePrefix {
        prefix: Vec<String>,
        decision: PrefixUpdateDecision,
        moved_sender: Option<oneshot::Sender<()>>,
    },
}

/// The LARGEST_OBJECT to answer a subscription update with, `None` inside
/// when every handler clone was dropped unanswered; `None` for REQUEST_ERROR
/// TIMEOUT.
pub(super) async fn subscription_answer(
    answer_receiver: UpdateAnswerReceiver,
) -> Option<Option<Location>> {
    match answer_receiver
        .within(version::CONTROL_MESSAGE_RESPONSE_TIMEOUT)
        .await
    {
        DueAnswer::Answered(largest) => Some(largest),
        DueAnswer::Dropped => Some(None),
        DueAnswer::TimedOut => None,
    }
}

pub(super) async fn namespace_prefix_answer(
    answer_receiver: NamespaceUpdateAnswerReceiver,
    prefix: Vec<String>,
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

/// REQUEST_OK with the LARGEST_OBJECT `answer` carries, or REQUEST_ERROR
/// TIMEOUT for an update the application did not answer in time (§10.6:
/// "could not be completed before an implementation specific timeout").
pub(super) async fn send_update_answer(sender: &StreamSender, answer: Option<Option<Location>>) {
    let message = match answer {
        Some(largest) => messages::encode_request_update_ok(largest),
        None => {
            tracing::warn!("REQUEST_UPDATE not answered in time; answering REQUEST_ERROR");
            messages::encode_request_error(RequestErrorCode::Timeout, "update not answered in time")
        }
    };
    if let Ok(message) = message
        && let Err(error) = sender.send(&message).await
    {
        tracing::debug!(%error, "could not answer REQUEST_UPDATE");
    }
}

/// The subscription state a REQUEST_UPDATE applies to, in draft-14's
/// SUBSCRIBE_UPDATE form: the end group is the last group plus 1, 0 for none.
/// A relative filter has no absolute start, so it starts at {0, 0}.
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
    }
}

fn filter_range(filter: FilterType) -> (Location, u64) {
    let start = filter
        .start_location(None)
        .expect("a filter without a Largest Object has a Start Location");
    (start, filter.update_end_group())
}

/// §10.9: a REQUEST_UPDATE carries only the parameters that change, while
/// draft-14's SUBSCRIBE_UPDATE carries the whole state, so the update is
/// applied to `baseline`. Also returns the SUBSCRIPTION_FILTER the update
/// carries: the baseline cannot hold a relative filter's Start Location.
pub(super) fn apply_update(
    baseline: &mut SubscribeUpdate,
    request_id: RequestId,
    parameters: Vec<Parameter>,
) -> (SubscribeUpdate, Option<FilterType>) {
    baseline.request_id = request_id;
    baseline.authorization_tokens.clear();
    // A request of this update only, not state the next one starts from.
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
    use bytes::Bytes;

    use super::{Parameter, apply_update, update_baseline};
    use crate::modules::moqt::control_plane::control_messages::messages::parameters::{
        authorization_token::AuthorizationToken, filter_type::FilterType, location::Location,
    };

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
        use bytes::BytesMut;
        use proptest::{collection::vec, prelude::*};

        use super::super::{apply_update, update_baseline};
        use crate::modules::moqt::control_plane::control_messages::messages::{
            parameters::{authorization_token::AuthorizationToken, filter_type::FilterType},
            subscribe_update::SubscribeUpdate,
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
            let (message_type, payload) = take_message(&mut framed).unwrap();
            match decode_message(message_type, payload) {
                Ok(Message::RequestUpdate(update)) => (update.request_id, update.parameters),
                decoded => panic!("decoded {decoded:?}"),
            }
        }

        /// Why draft-18 cannot send an update of the model: a DELETE token
        /// has no alias in the model (§10.2.2), and an `end_group` equal to
        /// the start group, a range of no group, has no End Group Delta
        /// (§5.1.2).
        fn unsendable(update: &SubscribeUpdate) -> bool {
            update
                .authorization_tokens
                .contains(&AuthorizationToken::Delete)
                || (update.end_group != 0 && update.end_group - 1 < update.start_location.group_id)
        }

        /// Whether a filter holds `group`, as §5.1.2 states it.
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

        /// Whether the model's range holds `group`: `end_group` is the last
        /// group plus 1, or 0 for an open end.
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
                    let encoded = encode_request_update(update.request_id, &update);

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
