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
        version::{UpdateAnswer, UpdateCredit},
    },
    object::Location,
    subscribe::FilterType,
};

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use futures::FutureExt;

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
    ) -> anyhow::Result<SentUpdate> {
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
        let mut sent_update = SentUpdate::new(&self.session, logical_id);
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
            sent_update.written(&connection, sent.await)?;
        }
        Ok(sent_update)
    }

    /// Waits until each connection with the subscription open takes another
    /// update of it, then locks `carried`: in that order, so that a move does
    /// not wait for the peer and an update given up on records nothing. Waits
    /// again when a move changed the connections meanwhile. `check` can refuse
    /// the current connection before the wait; a previous one it refuses is
    /// left out.
    ///
    /// Fails when the first connection, the current one, takes no update. A
    /// previous one is returned only if it takes one at once.
    async fn admit_then_lock(
        &self,
        logical_id: LogicalId,
        check: impl Fn(&Connection) -> Result<(), RequestFailure>,
    ) -> anyhow::Result<(Option<CarriedGuard<'_>>, Vec<Admitted>)> {
        loop {
            let connections = self.on_open_subscription_connections(logical_id);
            let mut admitted: Vec<Admitted> = Vec::with_capacity(connections.len());
            for (index, (connection, subscription_request_id)) in connections.iter().enumerate() {
                let credit = if index == 0 {
                    check(connection)?;
                    connection
                        .control
                        .admit_update(*subscription_request_id)
                        .await
                } else if check(connection).is_ok()
                    && let Some(Ok(credit)) = connection
                        .control
                        .admit_update(*subscription_request_id)
                        .now_or_never()
                {
                    Ok(credit)
                } else {
                    continue;
                };
                admitted.push((connection.clone(), *subscription_request_id, credit));
            }
            let carried = self.session.read_carried().await;
            let current = self.on_open_subscription_connections(logical_id);
            let unchanged = current.len() == connections.len()
                && current
                    .iter()
                    .zip(&connections)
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
        let connections =
            self.on_open_subscription_connections(LogicalId::new(subscription.request_id()));
        for (index, (connection, subscription_request_id)) in connections.into_iter().enumerate() {
            let request = async {
                let admitting = connection.control.admit_update(subscription_request_id);
                // A previous connection holds up no one.
                let credit = if index == 0 {
                    admitting.await?
                } else if let Some(credit) = admitting.now_or_never() {
                    credit?
                } else {
                    return Ok(false);
                };
                let reservation = connection.reserve_request_id().await?;
                Ok::<_, anyhow::Error>(
                    connection
                        .control
                        .send_new_group_request(credit, reservation, new_group_request)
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
        let mut sent_update = SentUpdate::new(&self.session, logical_id);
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
            sent_update.written(&connection, sent.await)?;
        }
        drop(carried);
        drop(recorded);
        sent_update.wait().await.map(drop)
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
    ) -> anyhow::Result<SentUpdate> {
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

/// How long a failed answer waits to be told that its connection closed.
const CUT_OFF_CLOSE_WAIT: Duration = Duration::from_millis(100);

/// One update as written to the connections of its subscription. The first
/// write, to the current connection, alone decides it.
struct SentUpdate {
    /// Weak, as a pending answer must not keep a dropped session open.
    session: Weak<SessionContext>,
    logical_id: LogicalId,
    /// The session's current generation as the update was written. A move
    /// commits under the carried write lock, and the writes hold the read
    /// lock, so only connections above it got the update from a move.
    written_in: u64,
    /// That connection, its generation and its answer. Weak, as the answer is
    /// cut off only once the move that closes the connection has dropped it.
    current: Option<(Weak<Connection>, u64, UpdateAnswer)>,
}

impl SentUpdate {
    fn new(session: &Arc<SessionContext>, logical_id: LogicalId) -> Self {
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
        end_group: filter_type.update_end_group(),
        subscriber_priority: subscription.subscriber_priority(),
        forward: subscription.forward(),
    }
}
