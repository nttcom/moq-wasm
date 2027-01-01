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
            connection::{Connection, LogicalRequestId},
            session_context::SessionContext,
        },
        version::UpdateAnswer,
    },
    object::Location,
    subscribe::FilterType,
};

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use super::Subscriber;

#[cfg(test)]
mod model_based_tests;

impl Subscriber {
    async fn write_update(
        &self,
        subscription: &Subscription,
        option: SubscribeUpdateOption,
        mut recorded: tokio::sync::MutexGuard<'_, Option<SubscribeUpdateOption>>,
        // The start of a range the update leaves as it is.
        unchanged_range: Option<Location>,
        start_on: impl Fn(&Connection) -> Location,
    ) -> anyhow::Result<SentUpdate> {
        #[cfg(test)]
        self.session
            .update_steps
            .before(UpdateStep::Computed(UpdateOption {
                forward: option.forward,
                priority: option.subscriber_priority,
                end_group_plus_one: option.end_group_plus_one,
                start: option.start_location.group_id,
            }))
            .await;
        *recorded = Some(option);
        #[cfg(test)]
        self.session.update_steps.before(UpdateStep::Recorded).await;
        let carried = self.session.read_carried().await;
        if let Some(carried) = &carried {
            carried.update(|carried| {
                let Some(carried) = carried.subscriptions.get_mut(&subscription.logical_id())
                else {
                    return;
                };
                carried.option.forward = option.forward;
                carried.option.subscriber_priority = option.subscriber_priority;
                if let Some(end_group) = option.end_group_plus_one.checked_sub(1) {
                    carried.option.filter_type = FilterType::AbsoluteRange {
                        location: option.start_location,
                        end_group,
                    };
                }
            });
        }
        let connections = self.on_open_subscription_connections(subscription.logical_id());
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
        let logical_id = subscription.logical_id();
        let mut sent_update = SentUpdate::new(&self.session, logical_id);
        for (connection, subscription_request_id) in connections {
            #[cfg(test)]
            self.session
                .update_steps
                .before(UpdateStep::Send {
                    generation: connection.generation,
                })
                .await;
            let sent = async {
                let reservation = connection.reserve_request_id().await?;
                let start_location = start_on(&connection);
                // A draft-18 update leaves the filter out to keep it: restated, a
                // relative one of a PUBLISH, resolved against the PUBLISH's
                // Largest Object, would move the start back. A carried start is
                // still stated.
                let keeps_filter = unchanged_range == Some(start_location);
                let subscribe_update = SubscribeUpdate {
                    request_id: reservation.request_id().get(),
                    subscription_request_id: subscription_request_id.get(),
                    start_location,
                    end_group_plus_one: option.end_group_plus_one,
                    subscriber_priority: option.subscriber_priority,
                    forward: option.forward,
                    authorization_tokens: vec![],
                    delivery_timeout: None,
                    new_group_request: None,
                };
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_subscribe_update(reservation, subscribe_update, keeps_filter)
                        .await?,
                )
            };
            sent_update.written(&connection, sent.await)?;
        }
        Ok(sent_update)
    }

    /// Asks the Original Publisher to start a new group, with a REQUEST_UPDATE
    /// that carries NEW_GROUP_REQUEST (draft-18 §10.2.13). `largest_group` is
    /// the largest Group ID of the track the caller knows; a relay passes the
    /// request on only while the track's largest group is not beyond it.
    /// Returns false without sending for a track without DYNAMIC_GROUPS,
    /// which §10.2.13 forbids asking; no draft-14 track has it. Also returns
    /// false when `largest_group` is `u64::MAX`: no later group can exist.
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
        let Some(new_group_request) =
            largest_group.map_or(Some(0), |group_id| group_id.checked_add(1))
        else {
            return Ok(false);
        };
        let mut sent = false;
        let connections = self.on_open_subscription_connections(subscription.logical_id());
        for (index, (connection, subscription_request_id)) in connections.into_iter().enumerate() {
            let request = async {
                let reservation = connection.reserve_request_id().await?;
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_new_group_request(
                            reservation,
                            subscription_request_id,
                            new_group_request,
                        )
                        .await?,
                )
            };
            match request.await {
                Ok(written) => sent |= written,
                Err(error) if index > 0 => {
                    tracing::debug!(%error, "the previous connection took no NEW_GROUP_REQUEST");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(sent)
    }

    /// Flips Forward and keeps the subscription's current range and priority,
    /// because a SUBSCRIBE_UPDATE may only narrow a subscription (draft-14
    /// §9.10). Draft-14 restates the range; draft-18 leaves the filter out.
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
            .write_repeat(subscription, false, |current| SubscribeUpdateOption {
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
    /// Forward State are repeated. On draft-18 that states the filter, whose
    /// Start Location a subscription from a PUBLISH resolved against that
    /// PUBLISH's Largest Object.
    ///
    /// No group is before group 0, and an End Group of 0 would leave the
    /// subscription open-ended (§9.10), so 0 unsubscribes instead: no
    /// PUBLISH_DONE follows.
    pub async fn end_before_group(
        &self,
        subscription: &Subscription,
        group_id: u64,
    ) -> anyhow::Result<()> {
        if group_id == 0 {
            return self.unsubscribe(subscription).await;
        }
        // Stated even when this end is recorded already: a call dropped before
        // its write leaves the record without the publisher having heard it.
        let answers = self
            .write_repeat(subscription, true, |current| SubscribeUpdateOption {
                end_group_plus_one: group_id,
                ..current
            })
            .await?;
        answers.wait().await.map(drop)
    }

    async fn repeat(
        &self,
        subscription: &Subscription,
        patch: impl FnOnce(SubscribeUpdateOption) -> SubscribeUpdateOption,
    ) -> anyhow::Result<()> {
        let answers = self.write_repeat(subscription, false, patch).await?;
        answers.wait().await.map(drop)
    }

    async fn write_repeat(
        &self,
        subscription: &Subscription,
        states_range: bool,
        patch: impl FnOnce(SubscribeUpdateOption) -> SubscribeUpdateOption,
    ) -> anyhow::Result<SentUpdate> {
        let last_update = subscription.last_update().clone();
        let recorded = last_update.lock().await;
        let current = repeated_update(subscription, &recorded);
        let option = patch(current);
        let start = option.start_location;
        let unchanged_range = (!states_range).then_some(start);
        self.write_update(
            subscription,
            option,
            recorded,
            unchanged_range,
            |connection| {
                connection
                    .carried_start(subscription.logical_id())
                    .map_or(start, |carried| carried.unwrap_or(Location::MAX).max(start))
            },
        )
        .await
    }
}

/// How long a failed answer waits to be told that its connection closed.
const CUT_OFF_CLOSE_WAIT: Duration = Duration::from_millis(100);

/// One update as written to the connections of its subscription. The first
/// write, to the current connection, alone decides it.
struct SentUpdate {
    /// Weak, as a pending answer must not keep a dropped session open.
    session: Weak<SessionContext>,
    logical_id: LogicalRequestId,
    /// The session's current generation as the update was written. A move
    /// commits under the carried write lock, and the writes hold the read
    /// lock, so only connections above it got the update from a move.
    written_in: u64,
    /// That connection, its generation and its answer. Weak, as the answer is
    /// cut off only once the move that closes the connection has dropped it.
    current: Option<(Weak<Connection>, u64, UpdateAnswer)>,
}

impl SentUpdate {
    fn new(session: &Arc<SessionContext>, logical_id: LogicalRequestId) -> Self {
        Self {
            session: Arc::downgrade(session),
            logical_id,
            written_in: session.connection().generation,
            current: None,
        }
    }

    /// Takes what writing to the next connection gave. After the first one,
    /// those are previous connections the move closes, which nothing waits for.
    fn written(
        &mut self,
        connection: &Arc<Connection>,
        sent: anyhow::Result<UpdateAnswer>,
    ) -> anyhow::Result<()> {
        match sent {
            Ok(answer) if self.current.is_none() => {
                let connection_and_answer =
                    (Arc::downgrade(connection), connection.generation, answer);
                self.current = Some(connection_and_answer);
            }
            Ok(_) => {}
            Err(error) if self.current.is_some() => {
                tracing::debug!(%error, "the previous connection took no update");
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// The Largest Object the answer told. An update whose answer fails once
    /// the session moved to a connection that took the subscription over
    /// succeeds: the move sent it there.
    async fn wait(self) -> anyhow::Result<Option<Location>> {
        let Some((connection, generation, answer)) = self.current else {
            return Ok(None);
        };
        let error = match answer.wait().await {
            Ok(largest) => return Ok(largest),
            Err(error) => error,
        };
        // A closed connection fails its updates before the session has moved.
        // The connection is held for this wait alone: its answer has already
        // failed, so holding it keeps none waiting.
        let closed = match connection.upgrade() {
            Some(connection) => connection.closed_within(CUT_OFF_CLOSE_WAIT).await.is_some(),
            None => true,
        };
        if closed {
            SessionContext::moved_past_unheld(&self.session, generation).await;
        }
        let Some(session) = self.session.upgrade() else {
            return Err(error);
        };
        // Not only the current one: it may have refused the subscription, which
        // then stays on the one before it.
        let taken_over = session.live_connections().iter().any(|newer| {
            newer.generation > self.written_in && newer.wire_request_id(self.logical_id).is_some()
        });
        if taken_over {
            return Ok(None);
        }
        Err(error)
    }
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
        end_group_plus_one: filter_type.end_group_plus_one(),
        subscriber_priority: subscription.subscriber_priority(),
        forward: subscription.forward(),
    }
}
