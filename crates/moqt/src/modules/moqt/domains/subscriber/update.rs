//! SUBSCRIBE_UPDATE (REQUEST_UPDATE on draft-18) of a live subscription.

use crate::{
    Subscription,
    modules::moqt::{
        control_plane::{
            control_messages::messages::subscribe_update::SubscribeUpdate,
            options::SubscribeUpdateOption,
        },
        domains::connection::Connection,
        version::UpdateAnswer,
    },
    object::Location,
    subscribe::FilterType,
};

use super::Subscriber;

impl Subscriber {
    /// Writes a SUBSCRIBE_UPDATE for `subscription` on each connection that
    /// carries it (draft-14 §9.10), with the Start Location `start_on` gives
    /// for that connection, and returns the answers to wait for.
    async fn write_update(
        &self,
        subscription: &Subscription,
        option: SubscribeUpdateOption,
        start_on: impl Fn(&Connection) -> Location,
    ) -> anyhow::Result<Vec<UpdateAnswer>> {
        subscription.last_update().set(option);
        let carried = self.session.read_carried().await;
        if let Some(carried) = &carried {
            carried.update(|carried| {
                let Some(carried) = carried.subscriptions.get_mut(&subscription.request_id())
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
        let mut answers = Vec::new();
        for (connection, subscription_request_id) in
            self.on_open_subscription_connections(subscription.request_id())
        {
            let reservation = connection.control.reserve_request_id().await?;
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
            answers.push(
                connection
                    .control
                    .send_subscribe_update(reservation, subscribe_update)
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
            self.on_open_subscription_connections(subscription.request_id())
        {
            let reservation = connection.control.reserve_request_id().await?;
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
        self.repeat(
            subscription,
            SubscribeUpdateOption {
                forward,
                ..repeated_update(subscription)
            },
        )
        .await
    }

    /// `update_forward` without waiting for the peer's answer: returns once
    /// the update is written, for a caller that must not wait on the peer,
    /// such as a relay's session worker, which handles the peer's other
    /// requests in turn.
    pub async fn send_forward_update(
        &self,
        subscription: &Subscription,
        forward: bool,
    ) -> anyhow::Result<()> {
        let option = SubscribeUpdateOption {
            forward,
            ..repeated_update(subscription)
        };
        self.write_repeat(subscription, option).await.map(drop)
    }

    /// Changes the Subscriber Priority (draft-14 §7.1) and repeats the
    /// subscription's current Start Location, End Group and Forward State.
    pub(crate) async fn update_priority(
        &self,
        subscription: &Subscription,
        subscriber_priority: u8,
    ) -> anyhow::Result<()> {
        self.repeat(
            subscription,
            SubscribeUpdateOption {
                subscriber_priority,
                ..repeated_update(subscription)
            },
        )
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
        self.repeat(
            subscription,
            SubscribeUpdateOption {
                end_group: group_id,
                ..repeated_update(subscription)
            },
        )
        .await
    }

    /// Sends `option`, which repeats the subscription's Start Location, with
    /// the later start a SUBSCRIBE sent again after GOAWAY established on its
    /// connection.
    async fn repeat(
        &self,
        subscription: &Subscription,
        option: SubscribeUpdateOption,
    ) -> anyhow::Result<()> {
        let answers = self.write_repeat(subscription, option).await?;
        wait_for(answers).await
    }

    async fn write_repeat(
        &self,
        subscription: &Subscription,
        option: SubscribeUpdateOption,
    ) -> anyhow::Result<Vec<UpdateAnswer>> {
        let start = option.start_location;
        self.write_update(subscription, option, |connection| {
            connection
                .carried_start(subscription.request_id())
                .map_or(start, |carried| carried.unwrap_or(Location::MAX).max(start))
        })
        .await
    }
}

/// On draft-18 an answer completes once the peer answers the REQUEST_UPDATE
/// (§10.9) and fails on REQUEST_ERROR or after the control message timeout;
/// draft-14 defines no response, so its answer completes once written.
async fn wait_for(answers: Vec<UpdateAnswer>) -> anyhow::Result<()> {
    for answer in answers {
        answer.wait().await?;
    }
    Ok(())
}

/// The last SUBSCRIBE_UPDATE sent for `subscription`, or before any update,
/// the range, priority and Forward State of its SUBSCRIBE or PUBLISH_OK.
/// `end_group` is the SUBSCRIBE_UPDATE field: the end group plus one, or 0
/// for an open-ended subscription. A subscription that delivers nothing
/// repeats [`Location::MAX`] as its start: at or below the Largest Object,
/// it restarts the subscription from past it (draft-18 §10.9.1), which
/// stays empty.
fn repeated_update(subscription: &Subscription) -> SubscribeUpdateOption {
    if let Some(last) = subscription.last_update().get() {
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
