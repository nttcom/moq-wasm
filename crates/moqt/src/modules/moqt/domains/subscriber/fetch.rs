use crate::modules::executor;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::telemetry::current_trace_context;
#[cfg(test)]
use crate::modules::test_support::pending_fetch_steps::PendingFetchStep;
use std::sync::Arc;

use crate::{
    RequestErrorCode, RequestFailure, Subscription,
    fetch::FetchOption,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                fetch::{Fetch, FetchParams},
                fetch_cancel::FetchCancel,
                fetch_ok::FetchOk,
                parameters::content_exists::ContentExists,
            },
            enums::ResponseMessage,
        },
        data_plane::stream::fetch_data_receiver::FetchDataReceiver,
        domains::{
            connection::{Connection, LogicalRequestId, WireRequestId},
            elapsed_ms,
            fetch_handle::{FetchHandle, FetchRemainder},
            request_failure::record_outcome,
            session_context::PendingFetch,
        },
        version::{Notification, OutgoingRequest, PendingResponse},
    },
    object::{GroupOrder, Location},
};

use super::Subscriber;

impl Subscriber {
    #[tracing::instrument(
        level = "info",
        name = "moqt.subscriber.fetch",
        skip_all,
        fields(
            track_namespace = %track_namespace,
            track_name = %track_name,
            request_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
        )
    )]
    pub async fn fetch(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: TrackName,
        start_location: Location,
        end_location: Location,
        option: FetchOption,
    ) -> Result<FetchHandle, RequestFailure> {
        let remainder = FetchRemainder::new(
            track_namespace.clone(),
            track_name.clone(),
            start_location,
            &option,
        );
        let fetch_params = FetchParams::Standalone {
            track_namespace: track_namespace.clone(),
            track_name: track_name.clone(),
            start_location,
            end_location,
        };
        record_outcome(
            self.send_fetch(
                self.session.connection(),
                fetch_params,
                option,
                Some(remainder),
                (track_namespace, track_name),
            )
            .await,
        )
    }

    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.fetch_cancel",
        skip_all,
        fields(request_id = %fetch.request_id)
    )]
    pub async fn fetch_cancel(&self, fetch: &FetchHandle) -> anyhow::Result<()> {
        let logical_id = LogicalRequestId::new(fetch.request_id);
        let Some((connection, request_id)) = self.on_live_connection(logical_id) else {
            self.session.take_fetch_receiver(logical_id);
            return Ok(());
        };
        self.session.remove_pending_fetch(&connection, request_id);
        connection
            .control
            .notify(Notification::FetchCancel(FetchCancel::new(
                request_id.get(),
            )))
            .await?;
        Ok(())
    }

    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.fetch_relative_joining",
        skip_all,
        fields(joining_request_id = %subscription.request_id(), joining_start = %joining_start)
    )]
    /// Sends a Relative Joining FETCH for `subscription` (draft-14 §9.16.2):
    /// the range starts at object 0 of the group `joining_start` groups
    /// before the subscription's Largest Location. The same range goes as a
    /// Standalone FETCH instead for a subscription a PUBLISH started, which a
    /// Joining FETCH cannot join, and on a connection after the one the
    /// subscription was first sent on (the session followed a GOAWAY); there,
    /// a subscription with no Largest Location fails with INVALID_RANGE
    /// without sending a request.
    pub async fn fetch_relative_joining(
        &mut self,
        subscription: &Subscription,
        joining_start: u64,
        option: FetchOption,
    ) -> Result<FetchHandle, RequestFailure> {
        let logical_id = subscription.logical_id();
        let connection = match self.on_live_connection(logical_id) {
            Some((connection, _)) => connection,
            None => self.session.connection(),
        };
        let remainder = joining_remainder(subscription, joining_start, &option);
        let joining_request_id = match subscription {
            Subscription::SubscriberInitiated(_) => connection.issued_request_id(logical_id),
            Subscription::PublisherInitiated(_) => None,
        };
        let fetch_params = if let Some(joining_request_id) = joining_request_id {
            FetchParams::RelativeJoining {
                joining_request_id: joining_request_id.get(),
                joining_start,
            }
        } else {
            let (ContentExists::True { location }, Some(remainder)) =
                (subscription.content_exists(), &remainder)
            else {
                return Err(RequestFailure::Rejected {
                    request_id: subscription.request_id(),
                    code: RequestErrorCode::InvalidRange,
                    reason: "no objects were published before the SUBSCRIBE".to_string(),
                });
            };
            FetchParams::Standalone {
                track_namespace: remainder.track_namespace.clone(),
                track_name: remainder.track_name.clone(),
                start_location: remainder.start,
                end_location: location.end_after(),
            }
        };
        let track = (
            subscription.track_namespace().clone(),
            subscription.track_name().clone(),
        );
        self.send_fetch(connection, fetch_params, option, remainder, track)
            .await
    }

    /// A Relative Joining FETCH naming `subscription`'s Request ID, as a peer
    /// may send for a PUBLISH, where `fetch_relative_joining` sends a
    /// standalone one.
    #[cfg(test)]
    pub(crate) async fn fetch_joining_by_request_id(
        &self,
        subscription: &Subscription,
        joining_start: u64,
    ) -> Result<FetchHandle, RequestFailure> {
        let fetch_params = FetchParams::RelativeJoining {
            joining_request_id: subscription.request_id(),
            joining_start,
        };
        let track = (
            subscription.track_namespace().clone(),
            subscription.track_name().clone(),
        );
        self.send_fetch(
            self.session.connection(),
            fetch_params,
            FetchOption::default(),
            None,
            track,
        )
        .await
    }

    async fn send_fetch(
        &self,
        connection: Arc<Connection>,
        fetch_params: FetchParams,
        option: FetchOption,
        remainder: Option<FetchRemainder>,
        (track_namespace, track_name): (TrackNamespace, TrackName),
    ) -> Result<FetchHandle, RequestFailure> {
        let sent = self
            .send_fetch_request(
                connection,
                fetch_params,
                &option,
                (track_namespace, track_name),
            )
            .await?;
        tracing::Span::current().record("request_id", sent.request_id.get());
        self.fetch_answered(sent, &option, remainder).await
    }

    pub(super) async fn send_fetch_request(
        &self,
        connection: Arc<Connection>,
        fetch_params: FetchParams,
        option: &FetchOption,
        (track_namespace, track_name): (TrackNamespace, TrackName),
    ) -> Result<SentFetch, RequestFailure> {
        let reservation = connection.reserve_request_id().await?;
        let request_id = reservation.request_id();
        #[cfg(test)]
        self.session
            .pending_fetch_steps
            .before(PendingFetchStep::Register)
            .await;
        let pending_fetch = self.session.register_pending_fetch(
            &connection,
            request_id,
            track_namespace,
            track_name,
        );
        let fetch = Fetch {
            request_id: request_id.get(),
            subscriber_priority: option.subscriber_priority,
            group_order: option.group_order,
            fetch_params,
            authorization_tokens: vec![],
            fill_timeout: option.fill_timeout.map(executor::millis),
            trace_context: current_trace_context(&connection.control),
        };
        #[cfg(test)]
        self.session
            .pending_fetch_steps
            .before(PendingFetchStep::Write)
            .await;
        let response = connection
            .send_request(reservation, OutgoingRequest::Fetch(fetch))
            .await?;
        Ok(SentFetch {
            connection,
            request_id,
            pending_fetch,
            response,
        })
    }

    pub(crate) async fn fetch_answered(
        &self,
        sent: SentFetch,
        option: &FetchOption,
        remainder: Option<FetchRemainder>,
    ) -> Result<FetchHandle, RequestFailure> {
        let track_namespace = remainder
            .as_ref()
            .map(|remainder| remainder.track_namespace.to_string());
        let track_name = remainder
            .as_ref()
            .map(|remainder| remainder.track_name.to_string());
        let SentFetch {
            connection,
            request_id,
            pending_fetch,
            response,
        } = sent;
        let sent_at = response.sent_at();
        #[cfg(test)]
        self.session
            .pending_fetch_steps
            .before(PendingFetchStep::Answer)
            .await;
        let response = response.response().await?.accept();
        match response {
            ResponseMessage::FetchOk(fetch_ok) => {
                tracing::info!(
                    request_id = fetch_ok.request_id,
                    track_namespace,
                    track_name,
                    duration_ms = elapsed_ms(sent_at),
                    "FETCH_OK received"
                );
                pending_fetch.keep();
                let mut handle = FetchHandle::new(FetchOk {
                    request_id: connection.logical_request_id(request_id).get(),
                    ..fetch_ok
                });
                handle.remainder = remainder.filter(|_| {
                    self.session.follows_go_away() && option.group_order != GroupOrder::Descending
                });
                Ok(handle)
            }
            ResponseMessage::FetchError(rejection) => {
                tracing::info!(
                    request_id = rejection.request_id,
                    track_namespace,
                    track_name,
                    error_code = ?rejection.code,
                    error_reason = %rejection.reason,
                    duration_ms = elapsed_ms(sent_at),
                    "FETCH_ERROR received"
                );
                Err(rejection.into())
            }
            _ => Err(RequestFailure::mismatched_response()),
        }
    }

    /// Waits for the response stream of an accepted FETCH. Fails when the
    /// connection ends first, or when the peer of a draft-18 session resets
    /// the request stream or sends GOAWAY on it (draft-18 §10.4) before the
    /// response stream arrives.
    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.accept_fetch_receiver",
        skip_all,
        fields(request_id = fetch_handle.request_id)
    )]
    pub async fn accept_fetch_receiver(
        &mut self,
        fetch_handle: &FetchHandle,
    ) -> anyhow::Result<FetchDataReceiver> {
        let request_id = fetch_handle.request_id;
        let mut channel = self
            .session
            .take_fetch_receiver(LogicalRequestId::new(request_id))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "fetch stream receiver already consumed for request_id: {}",
                    request_id
                )
            })?;
        let received = channel.receiver.recv().await;
        #[cfg(test)]
        self.session
            .pending_fetch_steps
            .before(PendingFetchStep::Received {
                stream: received.is_some(),
            })
            .await;
        let mut receiver =
            received.ok_or_else(|| anyhow::anyhow!("Failed to receive fetch stream"))?;
        receiver.set_group_order(fetch_handle.group_order);
        receiver.check_with(
            self.session
                .object_ledger(&channel.track_namespace, &channel.track_name),
        );
        if let Some(remainder) = fetch_handle.remainder.clone() {
            receiver.carry_with(self.session.clone(), remainder, fetch_handle.end_location);
        }
        Ok(receiver)
    }
}

pub(crate) struct SentFetch {
    connection: Arc<Connection>,
    request_id: WireRequestId,
    pending_fetch: PendingFetch,
    response: PendingResponse,
}

pub(crate) fn joining_remainder(
    subscription: &Subscription,
    joining_start: u64,
    option: &FetchOption,
) -> Option<FetchRemainder> {
    match subscription.content_exists() {
        ContentExists::True { location } => Some(FetchRemainder::new(
            subscription.track_namespace().clone(),
            subscription.track_name().clone(),
            Location {
                group_id: location.group_id.saturating_sub(joining_start),
                object_id: 0,
            },
            option,
        )),
        ContentExists::False => None,
    }
}

#[cfg(test)]
mod model_based_tests;
