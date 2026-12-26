#[cfg(test)]
use crate::modules::test_support::update_steps::{UpdateOption, UpdateStep};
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
        domains::connection::{Connection, LogicalId},
        version::UpdateAnswer,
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
    ) -> anyhow::Result<Vec<UpdateAnswer>> {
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
        for (connection, subscription_request_id) in connections {
            #[cfg(test)]
            self.session
                .update_steps
                .before(UpdateStep::Send {
                    generation: connection.generation,
                })
                .await;
            let credit = connection
                .control
                .admit_update(subscription_request_id)
                .await?;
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
            answers.push(
                connection
                    .control
                    .send_subscribe_update(credit, reservation, subscribe_update)
                    .await?,
            );
        }
        Ok(answers)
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
        let (carried, connections, credits) = loop {
            let connections = self.on_open_subscription_connections(logical_id);
            for (connection, _) in &connections {
                connection
                    .control
                    .check_filter_ranges(filters.range_count())?;
            }
            // Waited for before `carried` is locked: a move must not wait for
            // the peer, and filters given up on here were never in force.
            let credits = async {
                let mut credits = Vec::with_capacity(connections.len());
                for (connection, subscription_request_id) in &connections {
                    let admitted = connection.control.admit_update(*subscription_request_id);
                    credits.push(admitted.await?);
                }
                anyhow::Ok(credits)
            }
            .await;
            let carried = self.session.read_carried().await;
            // A move may have changed them during the wait.
            let current = self.on_open_subscription_connections(logical_id);
            if current.len() == connections.len()
                && current
                    .iter()
                    .zip(&connections)
                    .all(|(now, then)| Arc::ptr_eq(&now.0, &then.0) && now.1 == then.1)
            {
                break (carried, connections, credits?);
            }
        };
        last_update.set_range_filters(filters.clone());
        if let Some(carried) = &carried {
            carried.update(|carried| {
                if let Some(carried) = carried.subscriptions.get_mut(&logical_id) {
                    carried.option.range_filters = filters;
                }
            });
        }
        let mut answers = Vec::new();
        for ((connection, _), credit) in connections.into_iter().zip(credits) {
            let reservation = connection.reserve_request_id().await?;
            answers.push(
                connection
                    .control
                    .send_range_filter_update(credit, reservation, &update)
                    .await?,
            );
        }
        drop(carried);
        drop(recorded);
        wait_for(answers).await.map(drop)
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
        Ok(wait_for(answers))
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
        wait_for(answers).await.map(drop)
    }

    async fn write_repeat(
        &self,
        subscription: &Subscription,
        patch: impl FnOnce(SubscribeUpdateOption) -> SubscribeUpdateOption,
    ) -> anyhow::Result<Vec<UpdateAnswer>> {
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

/// The largest of the Largest Objects the answers told.
async fn wait_for(answers: Vec<UpdateAnswer>) -> anyhow::Result<Option<Location>> {
    let mut largest = None;
    for answer in answers {
        largest = largest.max(answer.wait().await?);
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
