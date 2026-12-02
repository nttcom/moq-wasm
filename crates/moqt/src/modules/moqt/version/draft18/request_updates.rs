//! REQUEST_UPDATE this side sends on a subscription's stream, and the
//! peer's answers to it (§10.9.1).

use bytes::BytesMut;

use super::{ControlChannel, encode_error, messages};
use crate::modules::{
    moqt::{
        control_plane::{
            control_messages::messages::subscribe_update::SubscribeUpdate, enums::RequestId,
        },
        version::{RequestIdReservation, UpdateAnswer, update_answer::UpdateOutcome},
    },
    transport::transport_send_stream::TransportSendError,
};

impl ControlChannel {
    /// Sends REQUEST_UPDATE on the stream of the subscription it updates
    /// (§10.9.1).
    pub(crate) async fn send_subscribe_update(
        &self,
        reservation: RequestIdReservation<'_>,
        update: SubscribeUpdate,
    ) -> Result<UpdateAnswer, TransportSendError> {
        debug_assert_eq!(update.request_id, reservation.request_id());
        let message =
            messages::encode_request_update(update.request_id, &update).map_err(encode_error)?;
        self.send_request_update(reservation, update.subscription_request_id, message)
            .await
    }

    pub(crate) async fn send_new_group_request(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        new_group_request: u64,
    ) -> Result<(), TransportSendError> {
        let message =
            messages::encode_new_group_request(reservation.request_id(), new_group_request)
                .map_err(encode_error)?;
        self.send_request_update(reservation, subscription_request_id, message)
            .await
            .map(drop)
    }

    /// The stream is the one this endpoint opened for its SUBSCRIBE or the
    /// one the peer opened for its PUBLISH.
    pub(super) async fn send_request_update(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: RequestId,
        message: BytesMut,
    ) -> Result<UpdateAnswer, TransportSendError> {
        let stream = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&subscription_request_id)
                .or_else(|| requests.incoming.get(&subscription_request_id))
                .cloned()
        };
        let Some(stream) = stream else {
            return Err(TransportSendError::ClosedStream);
        };
        // The waiter is queued only once the stream is held, so a caller
        // dropped while waiting for it leaves no waiter behind.
        let queued = stream.sender.queue(message).await;
        let update = stream.update_waiters.enqueue();
        let write = queued.write();
        self.consume(reservation);
        if let Err(error) = write.await {
            update.withdraw_unwritten();
            return Err(error);
        }
        Ok(update.written())
    }

    /// Hands the peer's REQUEST_OK or REQUEST_ERROR on `request_id`'s stream
    /// to the oldest REQUEST_UPDATE this side sent on it. A peer that
    /// coalesced several updates into one REQUEST_ERROR then ends the
    /// subscription (§10.9.1), which fails the updates still waiting.
    pub(super) fn answer_update(&self, request_id: RequestId, outcome: UpdateOutcome) {
        let waiters = {
            let requests = self.requests();
            requests
                .outgoing
                .get(&request_id)
                .or_else(|| requests.incoming.get(&request_id))
                .map(|stream| stream.update_waiters.clone())
        };
        if let Some(waiters) = waiters {
            waiters.answer_front(outcome);
        }
    }
}
