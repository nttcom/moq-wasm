//! Standalone and Joining FETCH, FETCH_CANCEL, and the FETCH data stream.

use crate::modules::telemetry::current_trace_context;
use std::sync::Arc;

use crate::{
    RequestErrorCode, RequestFailure, Subscription,
    fetch::FetchOption,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                fetch::Fetch, fetch::FetchParams, fetch_cancel::FetchCancel, fetch_ok::FetchOk,
                parameters::content_exists::ContentExists,
            },
            enums::{RequestId, ResponseMessage},
        },
        data_plane::stream::fetch_data_receiver::FetchDataReceiver,
        domains::{
            connection::{Connection, generation_of, logical_id},
            elapsed_ms,
            fetch_handle::{FetchHandle, FetchRemainder},
            namespace_tuple,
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
        track_namespace: String,
        track_name: String,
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
            track_namespace: namespace_tuple(&track_namespace),
            track_name: track_name.clone(),
            start_location,
            end_location,
        };
        let result = self
            .send_fetch(
                self.session.connection(),
                fetch_params,
                option,
                Some(remainder),
                (track_namespace, track_name),
            )
            .await;
        record_outcome(&result);
        result
    }

    #[tracing::instrument(
        level = "debug",
        name = "moqt.subscriber.fetch_cancel",
        skip_all,
        fields(request_id = %fetch.request_id)
    )]
    pub async fn fetch_cancel(&self, fetch: &FetchHandle) -> anyhow::Result<()> {
        let Some((connection, request_id)) = self.on_live_connection(fetch.request_id) else {
            return Ok(());
        };
        self.session.remove_pending_fetch(&connection, request_id);
        connection
            .control
            .notify(Notification::FetchCancel(FetchCancel::new(request_id)))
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
        let (connection, joining_request_id) = self
            .on_live_connection(subscription.request_id())
            .unwrap_or_else(|| (self.session.connection(), subscription.request_id()));
        let remainder = joining_remainder(subscription, joining_start, &option);
        // A later connection holds the subscription with a `resumed_filter`, never
        // Largest Object, so a Joining FETCH may not join it.
        let joinable = matches!(subscription, Subscription::SubscriberInitiated(_))
            && connection.generation == generation_of(subscription.request_id());
        let fetch_params = if joinable {
            FetchParams::RelativeJoining {
                joining_request_id,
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
                track_namespace: namespace_tuple(&remainder.track_namespace),
                track_name: remainder.track_name.clone(),
                start_location: remainder.start,
                end_location: location.end_after(),
            }
        };
        let track = (
            subscription.track_namespace().to_string(),
            subscription.track_name().to_string(),
        );
        self.send_fetch(connection, fetch_params, option, remainder, track)
            .await
    }

    /// `remainder` is what a session that follows GOAWAY asks the next
    /// connection for when the response stream is cut off; only an
    /// ascending FETCH is sent again.
    async fn send_fetch(
        &self,
        connection: Arc<Connection>,
        fetch_params: FetchParams,
        option: FetchOption,
        remainder: Option<FetchRemainder>,
        (track_namespace, track_name): (String, String),
    ) -> Result<FetchHandle, RequestFailure> {
        let sent = self
            .send_fetch_request(
                connection,
                fetch_params,
                &option,
                (track_namespace, track_name),
            )
            .await?;
        tracing::Span::current().record("request_id", sent.request_id);
        self.fetch_answered(sent, &option, remainder).await
    }

    pub(super) async fn send_fetch_request(
        &self,
        connection: Arc<Connection>,
        fetch_params: FetchParams,
        option: &FetchOption,
        (track_namespace, track_name): (String, String),
    ) -> Result<SentFetch, RequestFailure> {
        let reservation = connection.control.reserve_request_id().await?;
        let request_id = reservation.request_id();
        let pending_fetch = self.session.register_pending_fetch(
            &connection,
            request_id,
            track_namespace,
            track_name,
        );
        let fetch = Fetch {
            request_id,
            subscriber_priority: option.subscriber_priority,
            group_order: option.group_order,
            fetch_params,
            authorization_tokens: vec![],
            fill_timeout: option
                .fill_timeout
                .map(|timeout| u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            trace_context: current_trace_context(&connection.control),
        };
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
            .map(|remainder| remainder.track_namespace.as_str());
        let track_name = remainder
            .as_ref()
            .map(|remainder| remainder.track_name.as_str());
        let SentFetch {
            connection,
            pending_fetch,
            response,
            ..
        } = sent;
        let sent_at = response.sent_at();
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
                    request_id: logical_id(connection.generation, fetch_ok.request_id),
                    ..fetch_ok
                });
                handle.remainder = remainder.filter(|_| {
                    self.session.follows_go_away() && option.group_order != GroupOrder::Descending
                });
                Ok(handle)
            }
            ResponseMessage::FetchError(request_id, error_code, reason_phrase) => {
                tracing::info!(
                    request_id,
                    track_namespace,
                    track_name,
                    ?error_code,
                    %reason_phrase,
                    duration_ms = elapsed_ms(sent_at),
                    "FETCH_ERROR received"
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
            .fetch_receiver_map
            .lock()
            .expect("fetch_receiver_map poisoned")
            .remove(&request_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "fetch stream receiver already consumed for request_id: {}",
                    request_id
                )
            })?;
        let mut receiver = channel
            .receiver
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("Failed to receive fetch stream"))?;
        receiver.set_group_order(fetch_handle.group_order);
        receiver.check_with(
            self.session
                .object_ledger(&channel.track_namespace, &channel.track_name),
        );
        if let Some(remainder) = fetch_handle.remainder.clone() {
            receiver.carry_with(
                self.session.clone(),
                remainder,
                fetch_handle.end_location,
                fetch_handle.request_id,
            );
        }
        Ok(receiver)
    }
}

/// A FETCH written to the peer; `Subscriber::fetch_answered` reads its answer.
pub(crate) struct SentFetch {
    connection: Arc<Connection>,
    request_id: RequestId,
    pending_fetch: PendingFetch,
    response: PendingResponse,
}

/// What a session that follows GOAWAY asks the next connection for when the
/// response stream of a Joining FETCH of `subscription` is cut off.
pub(crate) fn joining_remainder(
    subscription: &Subscription,
    joining_start: u64,
    option: &FetchOption,
) -> Option<FetchRemainder> {
    match subscription.content_exists() {
        ContentExists::True { location } => Some(FetchRemainder::new(
            subscription.track_namespace().to_string(),
            subscription.track_name().to_string(),
            Location {
                group_id: location.group_id.saturating_sub(joining_start),
                object_id: 0,
            },
            option,
        )),
        ContentExists::False => None,
    }
}
