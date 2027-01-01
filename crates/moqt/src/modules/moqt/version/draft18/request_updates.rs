use bytes::BytesMut;

use super::{ControlChannel, encode_error, messages};
use crate::modules::{
    moqt::{
        control_plane::control_messages::messages::subscribe_update::SubscribeUpdate,
        domains::connection::WireRequestId,
        version::{RequestIdReservation, UpdateAnswer, update_answer::UpdateOutcome},
    },
    transport::transport_send_stream::TransportSendError,
};

impl ControlChannel {
    pub(crate) async fn send_subscribe_update(
        &self,
        reservation: RequestIdReservation<'_>,
        update: SubscribeUpdate,
        keeps_filter: bool,
    ) -> Result<UpdateAnswer, TransportSendError> {
        debug_assert_eq!(update.request_id, reservation.request_id().get());
        let message = messages::encode_request_update(update.request_id, &update, keeps_filter)
            .map_err(encode_error)?;
        self.send_request_update(
            reservation,
            WireRequestId::new(update.subscription_request_id),
            message,
        )
        .await
    }

    pub(crate) async fn send_new_group_request(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: WireRequestId,
        new_group_request: u64,
    ) -> Result<(), TransportSendError> {
        let message =
            messages::encode_new_group_request(reservation.request_id().get(), new_group_request)
                .map_err(encode_error)?;
        self.send_request_update(reservation, subscription_request_id, message)
            .await
            .map(drop)
    }

    pub(super) async fn send_request_update(
        &self,
        reservation: RequestIdReservation<'_>,
        subscription_request_id: WireRequestId,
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

    pub(super) fn answer_update(&self, request_id: WireRequestId, outcome: UpdateOutcome) {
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

#[cfg(test)]
mod model_based_tests;
