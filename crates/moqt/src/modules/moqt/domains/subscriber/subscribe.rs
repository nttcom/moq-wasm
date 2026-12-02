//! SUBSCRIBE, Joining FETCH subscriptions, and UNSUBSCRIBE.

use crate::modules::telemetry::current_trace_context;
use std::sync::Arc;

use crate::{
    RequestFailure, SubscriberInitiatedSubscription, Subscription, TrackProperties, TrackReader,
    fetch::FetchOption,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                fetch::FetchParams, parameters::content_exists::ContentExists,
                subscribe::Subscribe, subscribe_ok::SubscribeOk, unsubscribe::Unsubscribe,
            },
            enums::{RequestId, ResponseMessage},
        },
        domains::{
            connection::{Connection, logical_id},
            elapsed_ms, namespace_tuple,
            request_failure::record_outcome,
            session_context::CarriedSubscription,
        },
        version::{Notification, OutgoingRequest, PendingResponse, ReceivedResponse},
    },
    subscribe::{FilterType, SubscribeOption},
};

use super::{Subscriber, fetch::SentFetch};

impl Subscriber {
    #[tracing::instrument(
        level = "info",
        name = "moqt.subscriber.subscribe",
        skip_all,
        fields(
            track_namespace = %track_namespace,
            track_name = %track_name,
            subscriber_priority = option.subscriber_priority,
            forward = option.forward,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn subscribe(
        &mut self,
        track_namespace: String,
        track_name: String,
        option: SubscribeOption,
    ) -> Result<Subscription, RequestFailure> {
        let result = self
            .subscribe_joining(track_namespace, track_name, option, false)
            .await
            .map(|(subscription, _)| subscription);
        record_outcome(&result);
        result
    }

    /// With `joining`, a Relative Joining FETCH of the current group is written
    /// right behind the SUBSCRIBE on the same connection, before SUBSCRIBE_OK, so
    /// both are answered within one round trip. The peer handles requests in
    /// order, so the FETCH finds the subscription it joins (draft-14 §9.16.2).
    /// The `SentFetch` is `None` without `joining` or when the FETCH could not be
    /// written. Dropping it unanswered withdraws the FETCH.
    async fn subscribe_joining(
        &mut self,
        track_namespace: String,
        track_name: String,
        option: SubscribeOption,
        joining: bool,
    ) -> Result<(Subscription, Option<SentFetch>), RequestFailure> {
        let (carried, connection, message, response, joining_fetch) = loop {
            let carried = self.session.read_carried().await;
            let connection = self.session.connection();
            let sent = async {
                let sent =
                    send_subscribe_request(&connection, &track_namespace, &track_name, &option)
                        .await?;
                tracing::Span::current().record("request_id", sent.request_id);
                let joining_fetch = if joining {
                    self.send_joining_fetch(
                        &connection,
                        sent.request_id,
                        &track_namespace,
                        &track_name,
                        option.subscriber_priority,
                    )
                    .await
                    .inspect_err(|error| {
                        tracing::debug!(%error, "joining FETCH could not be sent");
                    })
                    .ok()
                } else {
                    None
                };
                let (message, response) = subscribe_ok(sent, &track_namespace, &track_name).await?;
                Ok((message, response, joining_fetch))
            }
            .await;
            match sent {
                Ok((message, response, joining_fetch)) => {
                    break (carried, connection, message, response, joining_fetch);
                }
                Err(error) => {
                    self.session
                        .resend_after(carried, &connection, error)
                        .await?
                }
            }
        };
        let logical_alias = match self
            .session
            .register_data_receiver(&connection, message.request_id, message.track_alias)
            .await
        {
            Ok(logical_alias) => logical_alias,
            Err(code) => {
                // The track alias is already bound to another active subscription.
                // draft-14 §9.8: the subscriber MUST close with DUPLICATE_TRACK_ALIAS.
                tracing::error!(
                    track_alias = message.track_alias,
                    "SUBSCRIBE_OK reused an in-use track alias; closing session"
                );
                connection.close_with_error(code, "SUBSCRIBE_OK reused an in-use track alias");
                // The close ends the subscription; no UNSUBSCRIBE is needed.
                response.accept();
                return Err(RequestFailure::ProtocolViolation(
                    "SUBSCRIBE_OK reused an in-use track alias",
                ));
            }
        };
        tracing::debug!(
            track_alias = message.track_alias,
            "subscriber registered incoming object receiver after SUBSCRIBE_OK"
        );
        let request_id = logical_id(connection.generation, message.request_id);
        if let Some(carried) = &carried {
            carried.update(|carried| {
                carried.subscriptions.insert(
                    request_id,
                    CarriedSubscription {
                        track_namespace: track_namespace.clone(),
                        track_name: track_name.clone(),
                        // A SUBSCRIBE sent again after GOAWAY resumes where
                        // this one got to; it needs no new group.
                        option: SubscribeOption {
                            new_group_request: None,
                            ..option.clone()
                        },
                    },
                )
            });
        }
        let message = SubscribeOk {
            request_id,
            track_alias: logical_alias,
            ..message
        };
        let end = self
            .session
            .event_sender
            .subscription_ends()
            .register(request_id);
        response.accept();
        let subscription = Subscription::SubscriberInitiated(SubscriberInitiatedSubscription::new(
            track_namespace,
            track_name,
            message,
            &option,
            end,
        ));
        Ok((subscription, joining_fetch))
    }

    async fn send_joining_fetch(
        &self,
        connection: &Arc<Connection>,
        subscribe_request_id: RequestId,
        track_namespace: &str,
        track_name: &str,
        subscriber_priority: u8,
    ) -> Result<SentFetch, RequestFailure> {
        let fetch_params = FetchParams::RelativeJoining {
            joining_request_id: subscribe_request_id,
            joining_start: 0,
        };
        self.send_fetch_request(
            connection.clone(),
            fetch_params,
            &FetchOption {
                subscriber_priority,
                ..FetchOption::default()
            },
            (track_namespace.to_string(), track_name.to_string()),
        )
        .await
    }

    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.unsubscribe",
        skip_all,
        fields(request_id = %subscription.request_id())
    )]
    pub async fn unsubscribe(&self, subscription: &Subscription) -> anyhow::Result<()> {
        self.session
            .event_sender
            .subscription_ends()
            .forget(subscription.request_id());
        if let Some(carried) = self.session.read_carried().await {
            carried.update(|carried| carried.subscriptions.remove(&subscription.request_id()));
        }
        for (connection, request_id) in self.on_live_connections(subscription.request_id()) {
            self.session
                .cancel_subscription(&connection, request_id)
                .await;
            if !connection.end_subscription(request_id) {
                continue;
            }
            connection
                .control
                .notify_end(Notification::Unsubscribe(Unsubscribe { request_id }))
                .await?;
        }
        Ok(())
    }

    /// Subscribes with Largest Object and reads the group that object is in from
    /// its first object, through a Relative Joining FETCH with offset 0
    /// (draft-14 §9.16.2). The reader yields the fetched objects before the live
    /// ones. A track without content, or a FETCH that fails, yields the live
    /// objects only. `option`'s `filter_type`, `forward` and
    /// `new_group_request` are replaced by Largest Object, Forward 1 and none.
    pub async fn subscribe_current_group(
        &mut self,
        track_namespace: String,
        track_name: String,
        option: SubscribeOption,
    ) -> Result<(Subscription, TrackReader), RequestFailure> {
        let option = SubscribeOption {
            filter_type: FilterType::LargestObject,
            forward: true,
            new_group_request: None,
            ..option
        };
        let (subscription, joining_fetch) = self
            .subscribe_joining(track_namespace, track_name, option, true)
            .await?;
        let reader = TrackReader::joining_current_group(
            Subscriber {
                session: self.session.clone(),
            },
            subscription.clone(),
            joining_fetch,
        );
        Ok((subscription, reader))
    }

    /// Subscribes with Largest Object and reads the track from the first
    /// object of a group (draft-18 §5.1.3.1). The SUBSCRIBE_OK decides which
    /// group. For a track with dynamic groups (§12.6) whose Largest Object
    /// ID is `new_group_after` or more, the Original Publisher is asked for
    /// a new group (§10.2.13) and the reader yields from that group on; when
    /// none arrives within `NEW_GROUP_WAIT`, the current group is fetched
    /// after all. For any other track a Joining FETCH of the current group
    /// is sent, and the reader yields its objects before the live ones.
    /// `option`'s `filter_type`, `forward` and `new_group_request` are replaced
    /// by Largest Object, Forward 1 and none.
    pub async fn subscribe_group_start(
        &mut self,
        track_namespace: String,
        track_name: String,
        new_group_after: u64,
        option: SubscribeOption,
    ) -> Result<(Subscription, TrackReader), RequestFailure> {
        let option = SubscribeOption {
            filter_type: FilterType::LargestObject,
            forward: true,
            new_group_request: None,
            ..option
        };
        let (subscription, _) = self
            .subscribe_joining(track_namespace, track_name, option, false)
            .await?;
        let subscriber = Subscriber {
            session: self.session.clone(),
        };
        let requested = new_group_request(
            subscription.track_properties(),
            subscription.content_exists(),
            new_group_after,
        );
        let reader = match requested {
            Some(largest_group) => {
                if let Err(error) = self
                    .request_new_group(&subscription, Some(largest_group))
                    .await
                {
                    tracing::debug!(%error, "NEW_GROUP_REQUEST could not be sent");
                }
                TrackReader::awaiting_new_group(subscriber, subscription.clone(), largest_group)
            }
            None => TrackReader::fetching_current_group(subscriber, subscription.clone()),
        };
        Ok((subscription, reader))
    }
}

/// The group a subscriber joining the track asks the publisher to end: the
/// largest one, when the track has dynamic groups (draft-18 §12.6) and that
/// group already holds more than `new_group_after` objects. `None` when
/// fetching the group's start is the better way in (§5.1.3.1), or the track
/// has no object.
fn new_group_request(
    track_properties: &TrackProperties,
    content_exists: ContentExists,
    new_group_after: u64,
) -> Option<u64> {
    match content_exists {
        ContentExists::True { location }
            if track_properties.dynamic_groups() && location.object_id >= new_group_after =>
        {
            Some(location.group_id)
        }
        _ => None,
    }
}

/// The SUBSCRIBE_OK, with `connection`'s wire ids, and its
/// `ReceivedResponse`: dropping that before `accept` sends UNSUBSCRIBE.
pub(crate) async fn send_subscribe(
    connection: &Arc<Connection>,
    track_namespace: &str,
    track_name: &str,
    option: &SubscribeOption,
) -> Result<(SubscribeOk, ReceivedResponse), RequestFailure> {
    let sent = send_subscribe_request(connection, track_namespace, track_name, option).await?;
    subscribe_ok(sent, track_namespace, track_name).await
}

/// A SUBSCRIBE written to the peer; `subscribe_ok` reads its answer.
struct SentSubscribe {
    request_id: RequestId,
    pending: PendingResponse,
}

async fn send_subscribe_request(
    connection: &Arc<Connection>,
    track_namespace: &str,
    track_name: &str,
    option: &SubscribeOption,
) -> Result<SentSubscribe, RequestFailure> {
    let reservation = connection.control.reserve_request_id().await?;
    let request_id = reservation.request_id();
    let subscribe = Subscribe {
        request_id,
        track_namespace: namespace_tuple(track_namespace),
        track_name: track_name.to_string(),
        subscriber_priority: option.subscriber_priority,
        group_order: option.group_order,
        forward: option.forward,
        filter_type: option.filter_type,
        authorization_tokens: vec![],
        delivery_timeout: option.delivery_timeout,
        rendezvous_timeout: option.rendezvous_timeout,
        new_group_request: option.new_group_request,
        trace_context: current_trace_context(&connection.control),
    };
    let pending = connection
        .send_request(reservation, OutgoingRequest::Subscribe(subscribe))
        .await?;
    Ok(SentSubscribe {
        request_id,
        pending,
    })
}

async fn subscribe_ok(
    SentSubscribe {
        request_id,
        pending,
    }: SentSubscribe,
    track_namespace: &str,
    track_name: &str,
) -> Result<(SubscribeOk, ReceivedResponse), RequestFailure> {
    let sent_at = pending.sent_at();
    let response = pending.response().await?;
    if let ResponseMessage::SubscribeOk(message) = response.message()
        && message.request_id == request_id
    {
        tracing::info!(
            request_id,
            track_namespace,
            track_name,
            track_alias = message.track_alias,
            duration_ms = elapsed_ms(sent_at),
            "SUBSCRIBE_OK received"
        );
        return Ok((message.clone(), response));
    }
    match response.accept() {
        ResponseMessage::SubscribeOk(_) => Err(RequestFailure::ProtocolViolation(
            "response for another request ID",
        )),
        ResponseMessage::SubscribeError(request_id, error_code, reason_phrase) => {
            tracing::info!(
                request_id,
                track_namespace,
                track_name,
                ?error_code,
                %reason_phrase,
                duration_ms = elapsed_ms(sent_at),
                "SUBSCRIBE_ERROR received"
            );
            Err(RequestFailure::Rejected {
                request_id,
                code: error_code,
                reason: reason_phrase,
            })
        }
        _ => Err(RequestFailure::ProtocolViolation(
            "response type does not match the request",
        )),
    }
}
