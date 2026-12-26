#[cfg(test)]
use crate::modules::test_support::update_steps::{UpdateOption, UpdateStep};
use crate::modules::transport::transport_send_stream::TransportSendError;
use crate::{
    RequestFailure, Subscription,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::range_filter::{FilterKind, RangeFilterUpdate},
                subscribe_update::SubscribeUpdate,
            },
            options::SubscribeUpdateOption,
        },
        domains::{
            connection::{Connection, LogicalId},
            session_context::{CarriedGuard, SessionContext},
        },
        version::{UpdateAnswer, UpdateCredit, UpdateFailure},
    },
    object::Location,
    subscribe::FilterType,
};

use std::sync::Arc;

use super::Subscriber;

#[cfg(test)]
mod model_based_tests;

/// A connection, the subscription's Request ID there, and the credit for one
/// update of it.
type Admitted = (
    Arc<Connection>,
    u64,
    Result<UpdateCredit, TransportSendError>,
);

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
        let logical_id = LogicalId::new(subscription.request_id());
        let (carried, admitted) = self.admit_then_lock(logical_id, |_| Ok(())).await?;
        *recorded = Some(option);
        #[cfg(test)]
        self.session.update_steps.before(UpdateStep::Recorded).await;
        if let Some(carried) = &carried {
            carried.update(|carried| {
                let Some(carried) = carried.subscriptions.get_mut(&logical_id) else {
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
        #[cfg(test)]
        {
            let mask = admitted.iter().fold(0u8, |mask, (connection, ..)| {
                mask | (1 << connection.generation)
            });
            self.session
                .update_steps
                .before(UpdateStep::Acquired { connections: mask })
                .await;
        }
        let mut answers = SentUpdates::new(self.session.clone(), logical_id);
        for (connection, subscription_request_id, credit) in admitted {
            #[cfg(test)]
            self.session
                .update_steps
                .before(UpdateStep::Send {
                    generation: connection.generation,
                })
                .await;
            let sent = async {
                let credit = credit?;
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
                    range_filters: RangeFilterUpdate::default(),
                };
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_subscribe_update(credit, reservation, subscribe_update)
                        .await?,
                )
            };
            answers.written(connection.generation, sent.await)?;
        }
        Ok(answers)
    }

    /// Waits until each connection with the subscription open takes another
    /// update of it, then locks `carried`: in that order, so that a move does
    /// not wait for the peer and an update given up on records nothing. Waits
    /// again when a move changed the connections meanwhile. `check` can refuse
    /// a connection before the wait.
    ///
    /// Fails when the first connection, the current one, takes no update. A
    /// later one's failure is returned in its place, to be reported once the
    /// ones before it are sent.
    async fn admit_then_lock(
        &self,
        logical_id: LogicalId,
        check: impl Fn(&Connection) -> Result<(), RequestFailure>,
    ) -> anyhow::Result<(Option<CarriedGuard<'_>>, Vec<Admitted>)> {
        loop {
            let connections = self.on_open_subscription_connections(logical_id);
            for (connection, _) in &connections {
                check(connection)?;
            }
            let mut admitted: Vec<Admitted> = Vec::with_capacity(connections.len());
            for (connection, subscription_request_id) in connections {
                let credit = connection
                    .control
                    .admit_update(subscription_request_id)
                    .await;
                admitted.push((connection, subscription_request_id, credit));
            }
            let carried = self.session.read_carried().await;
            let current = self.on_open_subscription_connections(logical_id);
            let unchanged = current.len() == admitted.len()
                && current
                    .iter()
                    .zip(&admitted)
                    .all(|(now, then)| Arc::ptr_eq(&now.0, &then.0) && now.1 == then.1);
            if !unchanged {
                continue;
            }
            if matches!(admitted.first(), Some((.., Err(_))))
                && let Some((.., Err(error))) = admitted.drain(..).next()
            {
                return Err(error.into());
            }
            return Ok((carried, admitted));
        }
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
            let credit = connection
                .control
                .admit_update(subscription_request_id)
                .await?;
            let reservation = connection.reserve_request_id().await?;
            sent |= connection
                .control
                .send_new_group_request(credit, reservation, new_group_request)
                .await?;
        }
        Ok(sent)
    }

    /// Changes the subscription's Range Filters with a REQUEST_UPDATE
    /// (draft-23 §9.5): each kind the update names is replaced or removed, the
    /// others stay. Waits for the peer's answer; a publisher that refuses the
    /// update ends the subscription. Fails with
    /// `RequestFailure::RangeFiltersUnsupported`, writing nothing, when the
    /// peer does not allow the filters then in force.
    pub async fn update_range_filters(
        &self,
        subscription: &Subscription,
        update: RangeFilterUpdate,
    ) -> anyhow::Result<()> {
        if update.is_empty() {
            return Ok(());
        }
        if update.kinds().contains(&FilterKind::TrackProperty) {
            return Err(RequestFailure::TrackPropertyFilterNotAllowed.into());
        }
        let last_update = subscription.last_update().clone();
        let recorded = last_update.lock().await;
        let mut filters = last_update.range_filters().clone();
        filters.apply(update.clone());
        let logical_id = LogicalId::new(subscription.request_id());
        let (carried, admitted) = self
            .admit_then_lock(logical_id, |connection| {
                connection
                    .control
                    .check_filter_ranges(filters.range_count())
            })
            .await?;
        last_update.set_range_filters(filters.clone());
        if let Some(carried) = &carried {
            carried.update(|carried| {
                if let Some(carried) = carried.subscriptions.get_mut(&logical_id) {
                    carried.option.range_filters = filters;
                }
            });
        }
        let mut answers = SentUpdates::new(self.session.clone(), logical_id);
        for (connection, _, credit) in admitted {
            let sent = async {
                let credit = credit?;
                let reservation = connection.reserve_request_id().await?;
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_range_filter_update(credit, reservation, &update)
                        .await?,
                )
            };
            answers.written(connection.generation, sent.await)?;
        }
        drop(carried);
        drop(recorded);
        answers.wait().await.map(drop)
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
    /// subscription finishes sending, and, when the peer limits unanswered
    /// updates (MAX_REQUEST_UPDATES) and that many are open, until it answers
    /// one. The returned future waits for that answer, for a caller that does
    /// so elsewhere, and resolves to the LARGEST_OBJECT of its REQUEST_OK
    /// (draft-18 §10.2.11): `None` when the peer told none, and at once on
    /// draft-14, which has no answer.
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
    fn new(session: Arc<SessionContext>, logical_id: LogicalId) -> Self {
        Self {
            session,
            logical_id,
            answers: Vec::new(),
        }
    }

    /// Adds what writing to the next connection gave. A failure after the
    /// first, the current one, is of a previous connection the move closes.
    fn written(
        &mut self,
        generation: u64,
        sent: anyhow::Result<UpdateAnswer>,
    ) -> anyhow::Result<()> {
        match sent {
            Ok(answer) => self.answers.push((generation, answer)),
            Err(error) if !self.answers.is_empty() => {
                tracing::debug!(%error, "the previous connection took no update");
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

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
