#[cfg(test)]
use crate::modules::test_support::update_steps::{UpdateOption, UpdateStep};
use crate::{
    Subscription,
    modules::moqt::{
        control_plane::{
            control_messages::messages::subscribe_update::SubscribeUpdate,
            options::SubscribeUpdateOption,
        },
        domains::{
            connection::{Connection, LogicalId},
            session_context::SessionContext,
        },
        version::{UpdateAnswer, UpdateFailure},
    },
    object::Location,
    subscribe::FilterType,
};

use std::sync::Arc;

use super::Subscriber;

#[cfg(test)]
mod model_based_tests;

impl Subscriber {
    async fn write_update(
        &self,
        subscription: &Subscription,
        option: SubscribeUpdateOption,
        mut recorded: tokio::sync::MutexGuard<'_, Option<SubscribeUpdateOption>>,
        start_on: impl Fn(&Connection) -> Location,
    ) -> anyhow::Result<SentUpdates> {
        #[cfg(test)]
        self.session
            .update_steps
            .before(UpdateStep::Computed(UpdateOption {
                forward: option.forward,
                priority: option.subscriber_priority,
                end_group: option.end_group,
                start: option.start_location.group_id,
            }))
            .await;
        *recorded = Some(option);
        #[cfg(test)]
        self.session.update_steps.before(UpdateStep::Recorded).await;
        let carried = self.session.read_carried().await;
        if let Some(carried) = &carried {
            carried.update(|carried| {
                let Some(carried) = carried
                    .subscriptions
                    .get_mut(&LogicalId::new(subscription.request_id()))
                else {
                    return;
                };
                carried.option.forward = option.forward;
                carried.option.subscriber_priority = option.subscriber_priority;
                if let Some(end_group) = option.end_group.checked_sub(1) {
                    carried.option.filter_type = FilterType::AbsoluteRange {
                        location: option.start_location,
                        end_group,
                    };
                }
            });
        }
        let connections =
            self.on_open_subscription_connections(LogicalId::new(subscription.request_id()));
        #[cfg(test)]
        {
            let mask = connections.iter().fold(0u8, |mask, (connection, _)| {
                mask | (1 << connection.generation)
            });
            self.session
                .update_steps
                .before(UpdateStep::Acquired { connections: mask })
                .await;
        }
        let mut answers = Vec::new();
        for (index, (connection, subscription_request_id)) in connections.into_iter().enumerate() {
            #[cfg(test)]
            self.session
                .update_steps
                .before(UpdateStep::Send {
                    generation: connection.generation,
                })
                .await;
            let sent = async {
                let reservation = connection.reserve_request_id().await?;
                let subscribe_update = SubscribeUpdate {
                    request_id: reservation.request_id(),
                    subscription_request_id,
                    start_location: start_on(&connection),
                    end_group: option.end_group,
                    subscriber_priority: option.subscriber_priority,
                    forward: option.forward,
                    authorization_tokens: vec![],
                    delivery_timeout: None,
                    new_group_request: None,
                };
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_subscribe_update(reservation, subscribe_update)
                        .await?,
                )
            };
            match sent.await {
                Ok(answer) => answers.push((connection.generation, answer)),
                // A previous connection the move is closing; only the current
                // one, written first, decides.
                Err(error) if index > 0 => {
                    tracing::debug!(%error, "the previous connection took no update");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(SentUpdates {
            session: self.session.clone(),
            logical_id: LogicalId::new(subscription.request_id()),
            answers,
        })
    }

    /// Asks the Original Publisher to start a new group, with a REQUEST_UPDATE
    /// that carries NEW_GROUP_REQUEST (draft-18 §10.2.13). `largest_group` is
    /// the largest Group ID of the track the caller knows; a relay passes the
    /// request on only while the track's largest group is not beyond it.
    /// Returns false without sending for a track without DYNAMIC_GROUPS,
    /// which §10.2.13 forbids asking; no draft-14 track has it.
    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.request_new_group",
        skip_all,
        fields(subscription_request_id = subscription.request_id())
    )]
    pub async fn request_new_group(
        &self,
        subscription: &Subscription,
        largest_group: Option<u64>,
    ) -> anyhow::Result<bool> {
        if !subscription.track_properties().dynamic_groups() {
            return Ok(false);
        }
        let new_group_request = largest_group.map_or(0, |group_id| group_id + 1);
        let mut sent = false;
        for (connection, subscription_request_id) in
            self.on_open_subscription_connections(LogicalId::new(subscription.request_id()))
        {
            let reservation = connection.reserve_request_id().await?;
            sent |= connection
                .control
                .send_new_group_request(reservation, subscription_request_id, new_group_request)
                .await?;
        }
        Ok(sent)
    }

    /// Flips Forward and repeats the subscription's current Start Location,
    /// End Group and priority, because a SUBSCRIBE_UPDATE may only narrow a
    /// subscription (draft-14 §9.10).
    pub async fn update_forward(
        &self,
        subscription: &Subscription,
        forward: bool,
    ) -> anyhow::Result<()> {
        self.repeat(subscription, |current| SubscribeUpdateOption {
            forward,
            ..current
        })
        .await
    }

    /// `update_forward` without waiting for the peer's answer: returns once
    /// the update is written, for a caller that must not wait on the peer,
    /// such as a relay's session worker, which handles the peer's other
    /// requests in turn. It can still wait while another update of the same
    /// subscription finishes sending; that wait ends with the send, not with
    /// the peer's answer. The returned future waits for that answer, for a
    /// caller that does so elsewhere, and resolves to the LARGEST_OBJECT of
    /// its REQUEST_OK (draft-18 §10.2.11): `None` when the peer told none,
    /// and at once on draft-14, which has no answer.
    pub async fn send_forward_update(
        &self,
        subscription: &Subscription,
        forward: bool,
    ) -> anyhow::Result<impl Future<Output = anyhow::Result<Option<Location>>> + use<>> {
        let answers = self
            .write_repeat(subscription, |current| SubscribeUpdateOption {
                forward,
                ..current
            })
            .await?;
        Ok(answers.wait())
    }

    pub(crate) async fn update_priority(
        &self,
        subscription: &Subscription,
        subscriber_priority: u8,
    ) -> anyhow::Result<()> {
        self.repeat(subscription, |current| SubscribeUpdateOption {
            subscriber_priority,
            ..current
        })
        .await
    }

    /// Ends the subscription before `group_id`: groups below it are still
    /// delivered and the publisher answers with PUBLISH_DONE once it has sent
    /// them (draft-14 §9.10, §9.12). The current Start Location, priority and
    /// Forward State are repeated.
    pub async fn end_before_group(
        &self,
        subscription: &Subscription,
        group_id: u64,
    ) -> anyhow::Result<()> {
        self.repeat(subscription, |current| SubscribeUpdateOption {
            end_group: group_id,
            ..current
        })
        .await
    }

    async fn repeat(
        &self,
        subscription: &Subscription,
        patch: impl FnOnce(SubscribeUpdateOption) -> SubscribeUpdateOption,
    ) -> anyhow::Result<()> {
        let answers = self.write_repeat(subscription, patch).await?;
        answers.wait().await.map(drop)
    }

    async fn write_repeat(
        &self,
        subscription: &Subscription,
        patch: impl FnOnce(SubscribeUpdateOption) -> SubscribeUpdateOption,
    ) -> anyhow::Result<SentUpdates> {
        let last_update = subscription.last_update().clone();
        let recorded = last_update.lock().await;
        let option = patch(repeated_update(subscription, &recorded));
        let start = option.start_location;
        self.write_update(subscription, option, recorded, |connection| {
            connection
                .carried_start(LogicalId::new(subscription.request_id()))
                .map_or(start, |carried| carried.unwrap_or(Location::MAX).max(start))
        })
        .await
    }
}

/// One update as written to the connections of its subscription, the current
/// one first.
struct SentUpdates {
    session: Arc<SessionContext>,
    logical_id: LogicalId,
    /// Each answer with its connection's generation. Not the connection, which
    /// would then outlive the move that closes it, and the answer with it.
    answers: Vec<(u64, UpdateAnswer)>,
}

impl SentUpdates {
    /// The largest of the Largest Objects the answers told. After a move only
    /// the current connection's answer decides: the move sent the update there,
    /// and closes the previous connection whether or not that one has answered.
    async fn wait(self) -> anyhow::Result<Option<Location>> {
        let (generations, answers): (Vec<_>, Vec<_>) = self.answers.into_iter().unzip();
        largest_told(answers, |index| {
            let current = self.session.connection();
            current.generation > generations[index]
                && current.wire_request_id(self.logical_id).is_some()
        })
        .await
    }
}

/// `moved_off` says whether the session has since moved off the connection of
/// `answers[index]`, to one that took the subscription over with this update.
async fn largest_told(
    answers: Vec<UpdateAnswer>,
    moved_off: impl Fn(usize) -> bool,
) -> anyhow::Result<Option<Location>> {
    let mut largest = None;
    for (index, answer) in answers.into_iter().enumerate() {
        match answer.wait().await {
            Ok(told) => largest = largest.max(told),
            // A previous connection.
            Err(_) if index > 0 => {}
            // Cut off by the move, not refused.
            Err(UpdateFailure::Ended) if moved_off(index) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(largest)
}

fn repeated_update(
    subscription: &Subscription,
    recorded: &Option<SubscribeUpdateOption>,
) -> SubscribeUpdateOption {
    if let Some(last) = *recorded {
        return last;
    }
    let largest = subscription.content_exists().largest();
    let filter_type = subscription.filter_type();
    SubscribeUpdateOption {
        start_location: filter_type.start_location(largest).unwrap_or(Location::MAX),
        end_group: filter_type.update_end_group(),
        subscriber_priority: subscription.subscriber_priority(),
        forward: subscription.forward(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::largest_told;
    use crate::{
        modules::moqt::{
            control_plane::error_codes::RequestErrorCode,
            version::{UpdateAnswer, UpdateWaiters},
        },
        object::Location,
    };

    /// An answer that came as REQUEST_OK with a Largest Group or as
    /// REQUEST_ERROR, or that was cut off (`None`).
    fn answer(outcome: Option<Result<u64, ()>>) -> UpdateAnswer {
        let waiters = Arc::new(UpdateWaiters::default());
        let answer = waiters.enqueue().written();
        if let Some(outcome) = outcome {
            waiters.answer_front(match outcome {
                Ok(group_id) => Ok(Some(Location {
                    group_id,
                    object_id: 0,
                })),
                Err(()) => Err((RequestErrorCode::InternalError, "refused".to_string())),
            });
        }
        answer
    }

    const ACCEPTED: Option<Result<u64, ()>> = Some(Ok(1));
    const REFUSED: Option<Result<u64, ()>> = Some(Err(()));
    const CUT_OFF: Option<Result<u64, ()>> = None;

    #[tokio::test]
    async fn only_the_current_connection_decides_whether_an_update_failed() {
        // Arrange: the answers, the current connection's first, whether the
        // session has moved off a connection since, and whether it succeeds
        let cases: [(&[_], bool, bool); 8] = [
            (&[ACCEPTED, REFUSED], false, true),
            (&[ACCEPTED, CUT_OFF], false, true),
            (&[REFUSED, ACCEPTED], false, false),
            (&[CUT_OFF, ACCEPTED], false, false),
            (&[REFUSED], false, false),
            (&[CUT_OFF], false, false),
            (&[CUT_OFF], true, true),
            // Refused before the move.
            (&[REFUSED], true, false),
        ];
        for (outcomes, moved_off, succeeds) in cases {
            let answers = outcomes.iter().copied().map(answer).collect();

            // Act
            let told = largest_told(answers, |_| moved_off).await;

            // Assert
            assert_eq!(told.is_ok(), succeeds, "{outcomes:?}, moved: {moved_off}");
        }
    }

    #[tokio::test]
    async fn an_update_tells_the_largest_object_of_the_answers_that_came() {
        // Arrange
        let answers = vec![answer(Some(Ok(2))), answer(Some(Ok(5))), answer(CUT_OFF)];

        // Act
        let told = largest_told(answers, |_| false).await.unwrap();

        // Assert
        assert_eq!(told.map(|location| location.group_id), Some(5));
    }
}
